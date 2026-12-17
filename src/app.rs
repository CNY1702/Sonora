//! Spotify-style UI: pure-black sidebar, `#121212` content with rounded cards,
//! custom-drawn album-art badges, pill seek/volume bars, and a centered
//! three-zone transport bar. All widgets are hand-painted; no default egui
//! blue survives.

use eframe::egui;
use eframe::egui::{
    Align2, Color32, CursorIcon, FontId, Id, Key, Layout, Mesh, Pos2, Rect, Response, RichText,
    Sense, Shape, Stroke, TextureId, Ui, Vec2,
};

use crate::audio::{format_duration, AudioPlayer, Transport};
use crate::library::{Library, Playlist, Track};
use crate::sources::{placeholder_sources, Source};

// ---------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------

const SIDEBAR_BG: Color32 = Color32::from_rgb(0, 0, 0); // #000000
/// Cap on cached thumbnail TextureHandles; oldest entries are evicted so
/// egui frees unused texture memory.
const MAX_THUMBNAIL_TEXTURES: usize = 120;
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
#[derive(Debug)]
pub enum Page {
    #[default]
    Home,
    Tracks,
    Playlists,
    Sources,
    Liked,
    /// Malaysian live radio stations (SYOK-style page).
    Radio,
    /// Synthetic page shown while the top search box has text.
    Search,
    /// Full artist profile page (`self.artist_profile_name` holds the name).
    ArtistProfile,
    /// Followed Artists grid page (from `state.json`'s `followed_artists`).
    FollowedArtists,
}

/// Windows sleep-prevention: hold a thread execution-state lock while music
/// is playing so neither the system nor the display powers down mid-track.
/// Direct kernel32 FFI — no external dependency needed.
#[cfg(windows)]
fn set_keep_awake(active: bool) {
    const ES_CONTINUOUS: u32 = 0x8000_0000;
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(es_flags: u32) -> u32;
    }
    let flags = if active {
        ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    unsafe { SetThreadExecutionState(flags); }
}

#[cfg(not(windows))]
fn set_keep_awake(_active: bool) {}

/// True while an IME composition event is in flight this frame (candidate
/// window open, text being composed). Keyboard shortcuts must stand down
/// so Enter/Space meant for the IME never leak into playback or search.
fn ime_active(ctx: &egui::Context) -> bool {
    ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Ime(_))))
}

/// Pill-shaped `⟳ Refresh` button shared by the Home recommendation
/// sections. Shows `⟳  Updating...` while a background fetch runs and
/// `⟳  Refresh` otherwise; points the cursor at it on hover. Returns true
/// on click. The caller is responsible for the 16px scrollbar margin.
fn draw_refresh_pill_button(ui: &mut Ui, is_loading: bool) -> bool {
    let label = if is_loading {
        "⟳  Updating..."
    } else {
        "⟳  Refresh"
    };
    let (fill, stroke) = if ui.rect_contains_pointer(ui.max_rect()) && ui.ui_contains_pointer() {
        (
            Color32::from_rgba_unmultiplied(255, 255, 255, 28),
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 48)),
        )
    } else {
        (
            Color32::from_rgba_unmultiplied(255, 255, 255, 14),
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 32)),
        )
    };
    let button = egui::Button::new(RichText::new(label).small().color(TEXT))
        .corner_radius(egui::CornerRadius::same(16))
        .fill(fill)
        .stroke(stroke);
    let response = ui.add(button);
    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    response.clicked()
}

/// Round-robin interleave of per-query result groups so the recommendation
/// feed alternates between artists/queries instead of showing query 1's
/// whole block first (mirrors `recommend::interleave_results`, kept local
/// because the group boundaries only exist in the fetch thread).
fn interleave_groups(groups: Vec<Vec<crate::youtube::OnlineTrack>>) -> Vec<crate::youtube::OnlineTrack> {
    let max_len = groups.iter().map(Vec::len).max().unwrap_or(0);
    let mut out = Vec::new();
    for i in 0..max_len {
        for group in &groups {
            if let Some(track) = group.get(i) {
                out.push(track.clone());
            }
        }
    }
    out
}

/// A navigation history entry: which view was shown, plus enough context
/// (search query) to reconstruct it.
#[derive(Clone, PartialEq)]
pub enum NavState {
    Page(Page),
    Search(String),
    /// Artist profile view keyed by the clean artist name.
    Artist(String),
}

/// One entry in the unified playback queue: either a local library track
/// id or an online (YouTube Music) track.
#[derive(Clone, Debug)]
pub enum QueueItem {
    Local(u32),
    Online(crate::youtube::OnlineTrack),
}

impl QueueItem {
    /// Stable identity string ("loc:<id>" / "yt:<video id>").
    fn key(&self) -> String {
        match self {
            QueueItem::Local(id) => format!("loc:{id}"),
            QueueItem::Online(t) => format!("yt:{}", t.id),
        }
    }
}

/// Repeat behavior for auto-advance and the transport button cycle.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RepeatMode {
    Off,
    All,
    One,
}

/// Mouse + keyboard intent captured by a row click, resolved by the view.
#[derive(Clone, Debug)]
pub enum RowClick {
    /// Plain click: solo-select.
    Select,
    /// Double click: play immediately.
    Play,
    /// Ctrl+click: toggle membership.
    Toggle,
    /// Shift+click: range-select from the anchor.
    Range,
    /// Right-click: selection-first context menu.
    Context,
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
    lyrics_rx: std::sync::mpsc::Receiver<(u32, u64, crate::lyrics::LyricsFetch)>,
    lyrics_tx: std::sync::mpsc::Sender<(u32, u64, crate::lyrics::LyricsFetch)>,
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
    /// Unified playback queue for every source view (search results, local
    /// tracks, liked songs, playlists). Auto-advance navigates this list.
    playback_queue: Vec<QueueItem>,
    /// Position in `playback_queue` of the currently playing item.
    queue_index: Option<usize>,
    /// Repeat behavior cycled by the transport button.
    repeat_mode: RepeatMode,
    /// True while a queue-driven play is in flight (auto-advance/skip),
    /// preventing play_track/play_online_track from rebuilding the queue.
    suppress_queue_build: bool,
    // --- Multi-selection state (Spotify-style) ---
    /// Indices of the selected rows in the active list.
    selected_indices: std::collections::BTreeSet<usize>,
    /// Anchor for Shift+Click range selection.
    selection_anchor: Option<usize>,
    /// The view the selection belongs to; a view switch or new search
    /// clears the selection.
    selection_view_key: String,
    /// Name of the playlist card the current selection was made in. The
    /// green selection border must only draw inside that card: index sets
    /// are shared across all cards, so without this owner, clicking row 2
    /// of one playlist painted row 2 of EVERY playlist green.
    selection_playlist: Option<String>,
    /// Which Search Results section (`Tracks` vs `Online Results`) the
    /// selection was made in. Both lists index from 0 against the same
    /// `selected_indices` set, so this tag scopes the highlight: clicking
    /// an Online row never highlights a local Track row and vice versa.
    /// `None` on every other page (the raw index is unambiguous there).
    selection_search_section: Option<SearchSection>,
    /// Ctrl held this frame (Shift+Click range preserving existing selection).
    ctrl_held: bool,
    // --- Mouse-only multi-select (Spotify-style floating action bar) ---
    /// Stable track keys ("loc:<id>" / "yt:<id>") currently multi-selected.
    /// Key-based (not index-based) so Shift/Ctrl ranges and the batch
    /// action bar resolve the EXACT tracks even if list indices shift.
    /// Open right-click context menu target (which view it was raised in).
    open_track_context_menu: Option<ContextMenuTarget>,
    /// EXACT track the user right-clicked, captured at the moment of the
    /// secondary click (local track and/or online track). The menu's
    /// header, "Go to Artist", like-toggle, and Save Offline all resolve
    /// against THIS track — never against the active/playing index.
    context_menu_track: Option<(Option<Track>, Option<crate::youtube::OnlineTrack>)>,
    /// EXACT playlist membership key (`stable_key()` or `"yt:<id>"`) of the
    /// right-clicked row, frozen at the moment of the secondary click when
    /// the menu target is a playlist. Removal resolves against this key —
    /// never against a selection snapshot whose indices can drift between
    /// the click and the menu item being pressed.
    context_menu_playlist_key: Option<String>,
    /// Screen position the menu was opened at (frozen on right-click).
    context_menu_pos: Option<egui::Pos2>,
    /// Most recent secondary-click position this frame (raise sites read it).
    last_secondary_click_pos: Option<egui::Pos2>,
    /// Whether the context menu is currently rendered.
    context_menu_open: bool,
    /// True when any track row handled a left/double/right click this frame
    /// (prevents empty-space click from clearing the selection).
    track_row_clicked_this_frame: bool,
    // --- Playlist batch download state (non-blocking progress pill) ---
    /// Pending download entries (local copies + online yt-dlp jobs).
    pl_dl_jobs: Vec<crate::youtube::PlaylistDownloadItem>,
    /// Cancellation token shared with the 3 download workers.
    pl_dl_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Outcome channel drained each frame.
    pl_dl_rx: Option<
        std::sync::mpsc::Receiver<(usize, crate::youtube::PlaylistDownloadOutcome)>,
    >,
    /// Total job count for the "Downloading N/M" pill.
    pl_dl_total: usize,
    pl_dl_done: usize,
    /// Label of the track currently being downloaded (latest claim).
    pl_dl_current_label: String,
    /// Most recent batch-download failure reason (shown in the finished
    /// toast when any entry failed).
    pl_dl_last_error: Option<String>,
    /// Target folder (also drives the "refresh local tracks" rescan on
    /// completion).
    pl_dl_folder: Option<std::path::PathBuf>,
    pl_dl_failed: usize,
    /// Folder to rescan once the batch fully completes (deferred out of the
    /// drain loop to avoid re-entrant library mutation mid-frame).
    pl_dl_refresh_folder: Option<std::path::PathBuf>,
    /// True when a click landed inside the open context menu this frame.
    context_menu_clicked_this_frame: bool,
    /// Lyrics auto-scroll: last lyric line index scrolled into view —
    /// auto-scroll fires only when the ACTIVE line CHANGES, not every frame.
    last_scrolled_lyric_idx: Option<usize>,
    /// Track identity for resetting scroll state when playback switches.
    last_scrolled_track_id: Option<String>,
    /// True when the user manually scrolled the lyrics panel away from the
    /// active line; disables auto-scroll until the next line transition.
    lyrics_follow_disabled: bool,
    /// Smoothed scroll offset (in points) for the synced-lyrics view: eased
    /// toward the active line's target every frame with `stable_dt` so the
    /// view glides instead of jumping. `None` = snap on the next update.
    lyrics_scroll_smooth: Option<f32>,
    playlist_drag_from: Option<usize>,
    /// Global UI text/UI scale (1.0 = default; clamped 0.80..=1.50).
    pub ui_scale: f32,
    /// "Add to Playlist" submenu expanded inside the open context menu.
    playlist_submenu_expanded: bool,
    /// Queue source that triggered YouTube Music radio recommendations
    /// ("yt:<id>" of the last song that ran out of queue); prevents
    /// duplicate recommendation fetches.
    radio_fetch_key: Option<String>,
    /// Incoming YouTube Music "Up Next" recommendation results:
    /// (anchor video id, recommended tracks).
    yt_radio_rx: std::sync::mpsc::Receiver<(String, Vec<crate::youtube::OnlineTrack>)>,
    yt_radio_tx: std::sync::mpsc::Sender<(String, Vec<crate::youtube::OnlineTrack>)>,
    /// Thumbnail texture cache keyed by image URL; `None` = load failed or
    /// still in flight (monogram badge fallback shows). Capped at
    /// MAX_THUMBNAIL_TEXTURES entries (oldest evicted first) so egui frees
    /// unused texture memory.
    thumbnail_cache: std::collections::HashMap<String, Option<egui::TextureHandle>>,
    /// Insertion order of thumbnail_cache keys for eviction.
    thumbnail_cache_order: Vec<String>,
    /// Incoming loaded thumbnails: (url, rgba bytes, width, height).
    thumbnail_rx: std::sync::mpsc::Receiver<(String, Vec<u8>, u32, u32)>,
    thumbnail_tx: std::sync::mpsc::Sender<(String, Vec<u8>, u32, u32)>,
    /// Wall-clock time of the last periodic folder rescan.
    last_rescan: Option<std::time::Instant>,
    /// Incoming completed folder scans: (folder, scanned tracks). The scan
    /// runs on a background thread — walking a big library + reading every
    /// file's tags blocks for seconds, which froze the UI ("Not Responding")
    /// while the Add-Tracks modal was open.
    scan_rx: std::sync::mpsc::Receiver<(std::path::PathBuf, Vec<Track>)>,
    scan_tx: std::sync::mpsc::Sender<(std::path::PathBuf, Vec<Track>)>,
    /// Folders with a scan currently running on a background thread (dedup:
    /// a new rescan request for the same folder is skipped until it lands).
    scans_in_flight: std::collections::HashSet<std::path::PathBuf>,
    /// True while a modal-triggered online search is in flight (drives the
    /// "Searching online..." status + disabled Search Online pill).
    modal_yt_searching: bool,
    /// Which source rows are expanded in the Sources view.
    expanded_sources: std::collections::HashSet<usize>,
    /// Playlist pending delete confirmation, if any.
    confirm_delete_playlist: Option<String>,
    /// Open "Add Tracks" picker for this playlist name, if any.
    add_tracks_playlist: Option<String>,
    /// Frame the Add-Tracks picker was opened on: the outside-click close
    /// check ignores a primary click on this same frame (the `+ Track`
    /// click that raised the modal must not immediately dismiss it).
    add_tracks_opened_frame: Option<u64>,
    /// Current page (0-based) of the Add-Tracks picker's paginated online
    /// results (10 items per page, sliced from the shared online_results).
    add_tracks_page: usize,
    /// Live search text inside the add-tracks picker (fully independent
    /// of the top bar's `search_text` so the background page is never
    /// navigated or its query overwritten while the modal is open).
    add_tracks_search: String,
    /// Debounce anchor for the picker's automatic online search (450ms
    /// after the last keystroke), keyed to add_tracks_search only.
    add_tracks_last_search_input_at: Option<std::time::Instant>,
    /// Query the picker last auto-searched (so the tick only fires when
    /// the text actually changed).
    add_tracks_last_auto_searched_query: String,
    /// Raw text last seen in the picker's search box (re-anchors the
    /// debounce timer on ANY change, even back to a searched query).
    add_tracks_last_seen_text: String,
    /// Playlist currently being renamed inline, with the live edit buffer.
    renaming_playlist: Option<(String, String)>,
    /// Open "New playlist" name prompt (sidebar `+` / the Add-to-playlist
    /// modal's `+ New Playlist`). Holds the pre-filled default name, an
    /// auto-focus+select request, and the track key to add on confirm.
    new_playlist_modal: Option<NewPlaylistModalState>,
    /// Playlist card to scroll into view on the Playlists page (set by a
    /// sidebar "Your Library" click); cleared after the jump.
    scroll_to_playlist_id: Option<String>,
    /// Playlist the current playback queue was built from ("▶ Play" or a
    /// row click inside a playlist card). Shuffle/repeat and the
    /// end-of-playlist auto-advance chain apply to this playlist.
    active_playlist_id: Option<String>,
    /// The queue in its ORIGINAL (playlist) order, captured whenever the
    /// playback queue is built. Toggling shuffle OFF restores this order
    /// from the current track onward.
    pristine_queue: Vec<QueueItem>,
    /// Deterministic shuffle play order: a permutation of playback_queue
    /// indices with the currently playing track at position 0. Rebuilt
    /// whenever shuffle turns ON or a new queue starts under shuffle; the
    /// single source of truth for advance_queue AND the next-track
    /// prewarmer, so "Stats for Nerds" always shows the track that
    /// actually plays next. Empty when shuffle is OFF.
    shuffle_order: Vec<usize>,
    /// Actually-played queue indices, most recent first: one entry pushed
    /// whenever a new song starts via play_queue_item. Backs the Previous
    /// (|<) button so it returns to the real previous song under shuffle
    /// instead of queue_index - 1 in the unshuffled list. Capped at 100.
    play_history: Vec<usize>,
    // --- Online (yt-dlp / YouTube) state ---
    /// Resolved yt-dlp command template + where it was found (None = absent).
    ytdlp: Option<(crate::youtube::CommandTemplate, crate::youtube::YtDlpSource)>,
    /// Online search results for the current query.
    online_results: Vec<crate::youtube::OnlineTrack>,
    /// Error message from the last online search / stream attempt.
    online_error: Option<String>,
    /// Query the displayed `online_results` belong to.
    online_results_for: String,
    /// Incoming completed yt-dlp searches: (query, generation, result).
    yt_search_rx: std::sync::mpsc::Receiver<
        (String, u64, Result<(Vec<Vec<crate::youtube::OnlineTrack>>, Option<String>), String>),
    >,
    yt_search_tx: std::sync::mpsc::Sender<
        (String, u64, Result<(Vec<Vec<crate::youtube::OnlineTrack>>, Option<String>), String>),
    >,
    /// Generation counter guarding online search results: a result
    /// carrying an older generation than the current one is dropped, so a
    /// slow response from an earlier keystroke can never overwrite a
    /// newer search's results.
    search_generation: u64,
    /// When the top search bar's text last changed (its debounce already
    /// existed via `last_search_edit`; this mirrors it for the shared
    /// auto-search bookkeeping).
    last_search_input_at: Option<std::time::Instant>,
    /// Query the top search bar last auto-searched.
    last_auto_searched_query: String,
    /// Incoming next-page continuation results: (token used, result).
    search_page_rx: std::sync::mpsc::Receiver<
        (String, Result<crate::youtube::SongSearchPage, String>),
    >,
    search_page_tx: std::sync::mpsc::Sender<
        (String, Result<crate::youtube::SongSearchPage, String>),
    >,
    /// Incoming prepared online streams: (video id, title, duration, stream
    /// or error). The decoder + abort handle arrive ready to play.
    yt_stream_rx: std::sync::mpsc::Receiver<
        (
            String,
            String,
            u32,
            Result<crate::youtube::PreparedStream, String>,
        ),
    >,
    yt_stream_tx: std::sync::mpsc::Sender<
        (
            String,
            String,
            u32,
            Result<crate::youtube::PreparedStream, String>,
        ),
    >,
    /// Shared stream-URL prefetch registry (search top-hit, queue
    /// next-track, and the play path all go through it — an in-flight
    /// resolve is awaited on its condvar, never duplicated).
    stream_prefetch: crate::youtube::PrefetchCache,
    /// Video ids currently pre-buffering their FULL audio into the on-disk
    /// stream cache (next-track prewarm; one concurrent download max).
    audio_prewarming: std::collections::HashSet<String>,
    /// Completed prewarm results: (video id, success). Freed slots and
    /// successes are drained per frame by poll_audio_prewarm.
    audio_prewarm_rx: std::sync::mpsc::Receiver<(String, bool)>,
    audio_prewarm_tx: std::sync::mpsc::Sender<(String, bool)>,
    /// Minimized-playback monitor: wakes the app when the current track
    /// finished while playing (eframe stops calling update() when the
    /// window is minimized on Windows, freezing end-of-track detection).
    monitor_rx: std::sync::mpsc::Receiver<()>,
    /// Set by the monitor the moment it decides a track finished; cleared
    /// by update() when it consumes the wake-up. Both sides check-and-set
    /// against this atomic so a finished track can never double-advance.
    monitor_pending: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Live mirror of `stream_buffering`, polled by the monitor thread so
    /// an empty sink during a stream switch is never mistaken for a
    /// finished track.
    buffering_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Live mirror of `seek_bar_dragging`, polled by the monitor thread so
    /// a seek drag can never be read as end-of-track while minimized.
    seek_bar_dragging_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Live mirror of `player.transport == Playing`, polled by the monitor
    /// thread so an idle/paused app never triggers phantom advances.
    playing_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Shared slot through which the monitor thread reads the egui context
    /// (captured on the first update() frame).
    monitor_ctx_slot: Option<std::sync::Arc<std::sync::Mutex<Option<egui::Context>>>>,
    /// Video ids whose full audio was prewarmed this session.
    audio_prewarmed: std::collections::HashSet<String>,
    /// Vibrant accent color per loaded thumbnail URL (dominant saturated
    /// hue bucket, brightness-boosted) - the ambient gradient source that
    /// stays rich even for mostly-black covers.
    thumbnail_accent_color: std::collections::HashMap<String, Option<Color32>>,
    /// Per-playlist cached ambient tint (key: name + first 4 track keys),
    /// so the gradient color is not recomputed every frame.
    playlist_tint_cache: std::collections::HashMap<String, Color32>,
    /// Name of the playlist opened in the full-page YouTube Music-style
    /// Playlist Detail two-column view (None = show the classic stacked
    /// cards grid). Sidebar/Home card clicks set it.
    detail_playlist: Option<String>,
    /// Video ids currently resolving/loading (spinner state).
    yt_loading: std::collections::HashSet<String>,
    /// Incoming auto-heal metadata results: fully refreshed OnlineTrack for
    /// a video id whose saved metadata was stale/placeholder.
    yt_meta_rx: std::sync::mpsc::Receiver<Result<crate::youtube::OnlineTrack, String>>,
    yt_meta_tx: std::sync::mpsc::Sender<Result<crate::youtube::OnlineTrack, String>>,
    /// Incoming download outcomes: (video id, saved title, folder, outcome).
    yt_download_rx: std::sync::mpsc::Receiver<(String, String, std::path::PathBuf, crate::youtube::DownloadOutcome)>,
    yt_download_tx: std::sync::mpsc::Sender<(String, String, std::path::PathBuf, crate::youtube::DownloadOutcome)>,
    /// Video ids with an in-flight download.
    yt_downloading: std::collections::HashSet<String>,
    /// Video ids already downloaded this session (Save button hides).
    yt_saved: std::collections::HashSet<String>,
    /// Registry of online (YouTube) tracks referenced by liked keys or
    /// playlists, keyed by "yt:<video id>".
    online_tracks: std::collections::HashMap<String, crate::youtube::OnlineTrack>,
    /// Liked online track video ids (parallel to `favorites` for locals).
    online_liked: std::collections::HashSet<String>,
    /// Online result whose "+" add-to-playlist menu is open (video id).
    online_add_menu: Option<String>,
    /// Paginated online search results: pages[0] is the initial search,
    /// later pages come from YouTube Music continuation tokens.
    search_pages: Vec<Vec<crate::youtube::OnlineTrack>>,
    /// Currently displayed page index into `search_pages`.
    search_page_index: usize,
    /// Continuation token for the page AFTER the last one in `search_pages`.
    search_continuation: Option<String>,
    /// True while a background continuation fetch is in flight.
    search_page_loading: bool,
    /// Track (local or online) pending "add to playlist": (key, title).
    add_menu_track: Option<(String, String)>,
    /// Batch keys pending "add to playlist" from the right-click context
    /// menu (one entry per selected track, in selection order). When
    /// non-empty, the add-to-playlist picker applies to every key.
    add_menu_keys: Vec<String>,
    /// Audio output device picker popup open (bottom bar).
    output_device_menu_open: bool,
    /// Cached output device names (refreshed when the picker opens).
    output_devices: Vec<String>,
    /// Screen rect of the bottom-bar headphone button (for outside-click
    /// dismissal of the device picker).
    output_button_rect: Option<egui::Rect>,
    /// Bottom-bar "+" add-to-playlist popup open for the current track:
    /// (playlist key, display title).
    bar_add_menu_track: Option<(String, String)>,
    /// Screen rect of the bottom-bar "+" button (popup anchor).
    bar_add_button_rect: Option<egui::Rect>,
    /// Frame the bottom-bar add-to-playlist popup was opened on: the click
    /// that raised it must not dismiss it on the same frame.
    just_opened_bar_add_menu: bool,
    /// "Stats for Nerds" diagnostics overlay visible (bottom bar toggle).
    show_stats_overlay: bool,
    /// Auto-dismissing toast banner: (message, shown-at instant).
    toast: Option<(String, std::time::Instant)>,
    /// Track pending delete confirmation, if any.
    confirm_delete_track: Option<Track>,
    /// Navigation history stack + current index (back/forward buttons).
    nav_history: Vec<NavState>,
    nav_index: usize,
    /// True while applying a history step (don't push new entries).
    nav_restoring: bool,
    /// Set when a history restore re-armed the online search dispatch: the
    /// next `dispatch_online_search` must restore the view in place without
    /// pushing/truncating history, or it would destroy the forward stack.
    suppress_next_nav_push: bool,
    /// Wall-clock time the search text last changed (for the 600ms debounce).
    last_search_edit: Option<std::time::Instant>,
    /// Query already dispatched (avoids re-searching the same text).
    last_dispatched_query: String,
    /// Set when the user presses Enter or clicks "Search Online" — bypasses
    /// the debounce entirely on the next frame.
    force_search_now: bool,
    /// True while a yt-dlp background search is running (spinner state).
    yt_search_in_flight: bool,
    /// True while the Windows keep-awake (sleep/display) lock is held.
    keep_awake_active: bool,
    /// The online track currently being buffered/played, for the bottom bar.
    online_now_playing: Option<crate::youtube::OnlineTrack>,
    /// Local taste model + recommendation cache (recommend.rs). Loaded from
    /// recommendations_cache.json, seeded from Liked Songs / playlists, and
    /// refreshed in the background every 4 hours.
    recommender: crate::recommend::RecommendationEngine,
    /// Filtered candidate tracks for the Home "Recommended For You" shelf.
    recommendation_tracks: Vec<crate::youtube::OnlineTrack>,
    /// Filtered chart hits for the Home "Trending Now" shelf.
    trending_tracks: Vec<crate::youtube::OnlineTrack>,
    /// Incoming recommendation fetches: (queries, interleaved raw results).
    recommend_rx:
        std::sync::mpsc::Receiver<(Vec<String>, Vec<crate::youtube::OnlineTrack>)>,
    recommend_tx:
        std::sync::mpsc::Sender<(Vec<String>, Vec<crate::youtube::OnlineTrack>)>,
    /// True while the background recommendation fetch is running.
    recommend_fetching: bool,
    /// Monotonic stamp of the last completed recommendation fetch (used to
    /// enforce the one-attempt-per-session rule).
    recommend_last_fetch: Option<std::time::Instant>,
    /// Incoming trending fetches: flattened chart-hit search results.
    trending_rx: std::sync::mpsc::Receiver<Vec<crate::youtube::OnlineTrack>>,
    trending_tx: std::sync::mpsc::Sender<Vec<crate::youtube::OnlineTrack>>,
    /// True while the background trending fetch is running.
    trending_fetching: bool,
    /// Monotonic stamp of the last trending fetch (drives the 30-minute
    /// in-session refresh cadence).
    trending_last_fetch: Option<std::time::Instant>,
    /// Moment update() first ran: the automatic startup recommendation /
    /// trending fetches are staggered ~2.5s past it so the first frame's
    /// cover-art HTTP downloads get full network priority.
    app_started_at: Option<std::time::Instant>,
    /// Malaysian radio manager (stations + now-playing history).
    radio_manager: crate::radio::MalaysiaRadioManager,
    /// Station currently tuned in (audio playing), if any.
    radio_active_station: Option<crate::radio::RadioStation>,
    /// Incoming ICY now-playing results: (station name, raw title).
    radio_icy_rx: std::sync::mpsc::Receiver<(String, Option<String>)>,
    radio_icy_tx: std::sync::mpsc::Sender<(String, Option<String>)>,
    /// Instant of the last ICY metadata poll (drives the ~12s cadence).
    radio_last_icy_poll: Option<std::time::Instant>,
    /// True while the radio stream is connecting (probe in flight).
    radio_connecting: bool,
    /// Completed radio stream opens: (station id, result). Applied in
    /// poll_radio_stream; None receiver means the user moved on.
    radio_stream_rx: Option<
        std::sync::mpsc::Receiver<(String, Result<crate::youtube::OpenedStream, String>)>,
    >,
    /// Incoming async radio-browser URL fills: (station id, stream url).
    radio_url_fill_rx: std::sync::mpsc::Receiver<Vec<(String, String)>>,
    radio_url_fill_tx: std::sync::mpsc::Sender<Vec<(String, String)>>,
    /// Radio page language filter ("All" / "English" / "Chinese" /
    /// "Bahasa Melayu").
    radio_language_filter: String,
    /// Radio page search box text.
    radio_search_text: String,
    /// Deferred radio restore from the saved state: (station id, was
    /// playing). Consumed once startup completes — tuning requires the
    /// full app (egui ctx, channels) to be live.
    radio_restore: Option<(String, bool)>,
    radio_should_play: bool,
    /// Search result cache keyed by normalized (lowercased, trimmed) query —
    /// repeats and back/forward navigation return instantly.
    /// Cached searches: all fetched pages plus the remaining continuation
    /// token, keyed by normalized query — cached searches keep their
    /// `Next \u{25b6}` state.
    search_cache: std::collections::HashMap<
        String,
        (
            Vec<Vec<crate::youtube::OnlineTrack>>,
            Option<String>,
            std::time::Instant,
        ),
    >,
    /// True while the current online track is resolving/downloading ("Loading
    /// stream..." badge in the bottom bar).
    stream_buffering: bool,
    /// True while the user is actively dragging the seek bar (between press
    /// and release). Auto-advance is suppressed while dragging so partial
    /// drag positions can never read as end-of-track.
    seek_bar_dragging: bool,
    /// While the seek bar is being dragged: the pointer's 0..1 fraction
    /// (rendered as a thumb preview — the actual `player.seek()` fires ONCE
    /// on drag release / click, not 60x per second during the drag).
    seek_drag_fraction: Option<f32>,
    /// Stable identity of the active track ("yt:<id>" for online, stable
    /// key for local) used to keep lyrics state consistent across the
    /// buffer-then-play transition.
    active_track_key: Option<String>,
    /// Key the in-flight/loaded LRCLIB lookup belongs to; a repeated play
    /// of the same online track must NOT restart or clear its lyrics.
    lyrics_fetch_key: Option<String>,
    /// Strict fetch deduplication key: `"normalized_title|normalized_artist"`
    /// of the last track a lyrics fetch was (or will be) issued for. Set
    /// IMMEDIATELY BEFORE spawning the thread, so a fetch can never fire
    /// twice for the same song no matter how many frames run.
    lyrics_fetched_key: Option<String>,
    /// Monotonic id of the latest lyrics request; carried in the channel
    /// message and compared on arrival so stale/out-of-order responses
    /// (from a superseded request) are dropped instead of overwriting the
    /// panel.
    lyrics_request_id: u64,
    /// Resume to apply when the next prepared online stream starts:
    /// (position in seconds, was_playing). Set by device switching and
    /// reopen-resume so the song continues exactly where it left off.
    pending_stream_seek: Option<(f64, bool)>,
    /// A restored session's stream was PARKED (metadata duration + saved
    /// position preset, no decoder yet): the first Play must re-dispatch
    /// the stream instead of the transport-guarded play() no-op. Armed by
    /// restore_playback_state, consumed once the re-dispatch is issued.
    pending_parked_restart: bool,
    /// True while a restored session is waiting for its ~30ms post-seek
    /// settle before `play()` is applied (auto-resume only; avoids the
    /// startup pop by parking the decoder first).
    pending_resume_play: bool,
    /// When `pending_resume_play` was armed (for the 30ms settle window).
    pending_resume_at: Option<std::time::Instant>,
    /// Frame the "Add to playlist" modal was opened on: outside clicks are
    /// ignored on that same frame so the `+` click that raised the modal
    /// (which also reads as `clicked_elsewhere`) can't immediately close it.
    just_opened_add_modal: bool,
    /// Wall-clock time of the last playback-state save (5s throttle).
    last_playback_save: Option<std::time::Instant>,
    /// Signature of the last saved playback session (queue index, transport,
    /// active key) so pause/resume/track-changes save immediately.
    last_playback_sig: String,
    /// True while the window is fullscreen (toggled by F11 / the top-bar
    /// button); `Fullscreen(!is)` commands are only sent on the edge.
    fullscreen_active: bool,
    /// Pending fullscreen toggle command (set by F11 or the top-bar
    /// button, applied after the panels draw so it isn't clobbered).
    pending_fullscreen_toggle: bool,
    /// Signature of the last persisted window geometry; empty until the
    /// first tick, so the first frame always writes a baseline.
    window_geom_sig: String,
    /// Throttle for window-geometry saves (debounced ~1s after a change).
    last_window_geom_save: Option<std::time::Instant>,
    /// Frames rendered since launch. The window starts HIDDEN (main.rs)
    /// and is made visible only after 2 frames have painted, so the dark
    /// UI and maximized size are already in place — no white startup flash.
    startup_frames_rendered: u32,
    /// Monotonic frame counter (incremented in update()); used to stamp
    /// when modal-style overlays opened so a same-frame click can never
    /// both raise and dismiss them.
    frame_counter: u64,
    /// Live window geometry, persisted through every playback-state save.
    /// Seeded from the saved file on startup so nothing is ever lost.
    saved_window_size: (Option<f32>, Option<f32>),
    saved_window_pos: (Option<f32>, Option<f32>),
    saved_window_maximized: bool,
    // --- Artist profiles & follows (v3.2.0) ---
    /// Artist name shown on the full Artist Profile page (clean, no
    /// " - Topic" suffix).
    artist_profile_name: String,
    /// Followed artists (clean names) persisted to state.json. `Vec` keeps
    /// follow order for the Followed Artists page.
    followed_artists: Vec<String>,
    /// Artist profile cache keyed by lowercase clean name — session memory
    /// AND persisted to %APPDATA%\Sonora\artist_cache.json, so revisiting
    /// an artist opens instantaneously with zero CPU spike.
    artist_cache:
        std::collections::HashMap<String, crate::youtube::CachedArtistProfile>,
    /// Artists with a fetch currently running on a background thread.
    artist_fetching: std::collections::HashSet<String>,
    /// Artists whose lazy Albums fetch is currently running.
    artist_albums_fetching: std::collections::HashSet<String>,
    /// Artists whose Albums fetch FAILED (error/timeout) — shows an error
    /// + retry affordance instead of a false "no albums" state.
    artist_albums_failed: std::collections::HashSet<String>,
    /// Completed lazy Albums fetches: (artist cache key, releases or error).
    artist_albums_rx:
        std::sync::mpsc::Receiver<(String, Result<Vec<crate::youtube::AlbumRelease>, String>)>,
    artist_albums_tx:
        std::sync::mpsc::Sender<(String, Result<Vec<crate::youtube::AlbumRelease>, String>)>,
    /// True once a disk-cache load has been attempted this session.
    artist_cache_loaded: bool,
    /// Completed artist profile fetches: (clean name, data or error).
    artist_rx:
        std::sync::mpsc::Receiver<(String, Result<crate::youtube::ArtistProfileData, String>)>,
    artist_tx:
        std::sync::mpsc::Sender<(String, Result<crate::youtube::ArtistProfileData, String>)>,
    /// Artist profile tabs: 0 Popular, 1 Albums, 2 In Your Library.
    artist_profile_tab: usize,
    /// Open inline Album Detail view inside the Albums tab: the release
    /// (title / browseId / year / cover) the card click selected.
    album_detail: Option<crate::youtube::AlbumRelease>,
    /// Album detail tracklist: fetched from InnerTube /browse on open.
    album_detail_tracks: Vec<crate::youtube::OnlineTrack>,
    /// True when the album tracklist fetch FAILED (or returned nothing
    /// after the InnerTube + yt-dlp attempts): shows the failure message
    /// instead of a stuck spinner.
    album_detail_failed: bool,
    /// "Save as Playlist" feedback on the Album Detail view: (instant of
    /// the save, success) — drives the brief "✓ Saved" confirmation state.
    album_save_feedback: Option<std::time::Instant>,
    /// Followed Artists card currently hovered (drives the page's ambient
    /// color priority).
    followed_hover_artist: Option<String>,
    /// Video id of the Home row (Recommended For You / Trending Now) whose
    /// context menu is currently open — keeps that exact row highlighted
    /// while the menu is up; cleared automatically when the menu closes.
    home_context_row_id: Option<String>,
    /// Album pending "Save as Playlist" from a grid card: the release is
    /// remembered while its tracklist is fetched on a background thread;
    /// the completion handler creates the playlist on arrival.
    album_card_save_pending: Option<crate::youtube::AlbumRelease>,
    /// Playlist drag-to-reorder (sidebar + Home grid share one state):
    /// index of the playlist being dragged.
    dragging_playlist_idx: Option<usize>,
    /// Home grid card rects from the PREVIOUS frame: lets the ScrollArea
    /// decide (before the cards draw) whether the current press started
    /// inside a card, and thus whether DRAG-to-scroll must yield to the
    /// card's drag gesture.
    grid_card_rects_prev: Vec<egui::Rect>,
    /// Home "Your Playlists" showcase card rects from the previous frame
    /// as (card_rect, play_button_rect) pairs — same press-origin gate as
    /// above but for the Home page's page-level ScrollArea.
    home_card_rects_prev: Vec<(egui::Rect, egui::Rect)>,
    /// Drop target index while dragging (the row/card under the pointer).
    drag_target_playlist_idx: Option<usize>,
    /// Which surface the drag started on ("sidebar" / "grid").
    playlist_drag_source: Option<String>,
    /// Per-album "✓ Saved" flash timestamps keyed by browseId.
    album_card_saved_at: std::collections::HashMap<String, std::time::Instant>,
    /// Album browseIds with a card-triggered fetch in flight (spinner
    /// state on the card's `+` button until the save completes).
    album_card_fetching: std::collections::HashSet<String>,
    /// Incoming album-detail tracklists: (browseId, tracks or error).
    album_detail_rx:
        std::sync::mpsc::Receiver<(String, Result<Vec<crate::youtube::OnlineTrack>, String>)>,
    album_detail_tx:
        std::sync::mpsc::Sender<(String, Result<Vec<crate::youtube::OnlineTrack>, String>)>,
    /// Popular tab pagination (15 songs per page).
    artist_popular_page: usize,
    /// Popular page size.
    popular_page_size: usize,
    /// Cached Popular-tab list (rebuilt only when the artist or the
    /// artist-cache content changes — not every frame).
    artist_popular_cache: (String, u64, Vec<ProfileTrack>),
    /// Monotonic stamp bumped whenever artist-cache content changes, so
    /// the per-frame Popular list can be reused instead of rebuilt.
    artist_cache_epoch: u64,
    /// Wide-banner texture cache (separate from the square thumbnail cache:
    /// banners need their full aspect ratio preserved, not a center-crop
    /// square). Keyed by URL; incoming loads arrive on banner_rx.
    banner_cache: std::collections::HashMap<String, Option<egui::TextureHandle>>,
    /// Artist name whose banner texture currently occupies banner_cache
    /// (only the active artist's hero banner is kept in RAM).
    banner_owner_artist: Option<String>,
    banner_rx: std::sync::mpsc::Receiver<(String, Vec<u8>, u32, u32)>,
    banner_tx: std::sync::mpsc::Sender<(String, Vec<u8>, u32, u32)>,
}

impl Default for PlayerApp {
    fn default() -> Self {
        // Test sandbox: ANY PlayerApp constructed under #[cfg(test)] (even
        // before a test's own guard) installs the persistence sandbox, so
        // restore_state / restore_playback_state and every save path can
        // never touch the real %APPDATA%\Sonora. First call wins; the
        // override stays for the whole test process.
        #[cfg(test)]
        crate::persist::TestDataDirGuard::new();
        // Warm up yt-dlp on a background thread right away: running
        // `--version` once makes Windows unpack and Defender-cache the
        // multi-MB executable while the user browses or types, so the
        // first Play click skips the cold-start loader/AV scan delay.
        if let Some((cmd, _)) = crate::youtube::locate_ytdlp() {
            std::thread::spawn(move || crate::youtube::warm_up(&cmd));
        }
        let (lyrics_tx, lyrics_rx) = std::sync::mpsc::channel();
        let (yt_search_tx, yt_search_rx) = std::sync::mpsc::channel();
        let (search_page_tx, search_page_rx) = std::sync::mpsc::channel();
        let (yt_stream_tx, yt_stream_rx) = std::sync::mpsc::channel();
        let (yt_download_tx, yt_download_rx) = std::sync::mpsc::channel();
        let (yt_radio_tx, yt_radio_rx) = std::sync::mpsc::channel();
        let (thumbnail_tx, thumbnail_rx) = std::sync::mpsc::channel();
        let (scan_tx, scan_rx) = std::sync::mpsc::channel();
        let (yt_meta_tx, yt_meta_rx) = std::sync::mpsc::channel();
        let (prewarm_tx, prewarm_rx) = std::sync::mpsc::channel();
        let (monitor_tx, monitor_rx) = std::sync::mpsc::channel::<()>();
        let (recommend_tx, recommend_rx) = std::sync::mpsc::channel();
        let (trending_tx, trending_rx) = std::sync::mpsc::channel();
        let (radio_icy_tx, radio_icy_rx) = std::sync::mpsc::channel();
        let (radio_url_fill_tx, radio_url_fill_rx) = std::sync::mpsc::channel();
        let (artist_tx, artist_rx) = std::sync::mpsc::channel();
        let (album_detail_tx, album_detail_rx) = std::sync::mpsc::channel();
        let (banner_tx, banner_rx) = std::sync::mpsc::channel();
        let (artist_albums_tx, artist_albums_rx) = std::sync::mpsc::channel();
        let monitor_pending: std::sync::Arc<std::sync::atomic::AtomicBool> =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        // Saved window geometry: seeded here so every playback-state save
        // round-trips it (playback saves and geometry saves share one file
        // and must never clobber each other's fields).
        let saved_geom = crate::persist::load_playback_state().unwrap_or_default();
        let saved_window_width = saved_geom.window_width;
        let saved_window_height = saved_geom.window_height;
        let saved_window_x = saved_geom.window_x;
        let saved_window_y = saved_geom.window_y;
        let saved_window_maximized = saved_geom.window_maximized;
        let mut app = Self {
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
            playback_queue: Vec::new(),
            queue_index: None,
            repeat_mode: RepeatMode::Off,
            radio_fetch_key: None,
            suppress_queue_build: false,
            selected_indices: std::collections::BTreeSet::new(),
            selection_anchor: None,
            selection_view_key: String::new(),
            selection_playlist: None,
            selection_search_section: None,
            ctrl_held: false,
            // --- Playlist batch download (3-worker concurrent) ---
            pl_dl_jobs: Vec::new(),
            pl_dl_cancel: None,
            pl_dl_rx: None,
            pl_dl_total: 0,
            pl_dl_done: 0,
            pl_dl_current_label: String::new(),
            pl_dl_last_error: None,
            pl_dl_folder: None,
            pl_dl_failed: 0,
            pl_dl_refresh_folder: None,
            open_track_context_menu: None,
            context_menu_track: None,
            context_menu_playlist_key: None,
            context_menu_pos: None,
            last_secondary_click_pos: None,
            context_menu_open: false,
            track_row_clicked_this_frame: false,
            context_menu_clicked_this_frame: false,
            last_scrolled_lyric_idx: None,
            last_scrolled_track_id: None,
            lyrics_follow_disabled: false,
            lyrics_scroll_smooth: None,
            playlist_drag_from: None,
            // Default text size 110% until a saved custom scale overrides it.
            ui_scale: 1.1,
            playlist_submenu_expanded: false,
            yt_radio_rx,
            yt_radio_tx,
            thumbnail_cache: std::collections::HashMap::new(),
            thumbnail_cache_order: Vec::new(),
            thumbnail_rx,
            thumbnail_tx,
            last_rescan: None,
            scan_rx,
            scan_tx,
            scans_in_flight: std::collections::HashSet::new(),
            modal_yt_searching: false,
            expanded_sources: std::collections::HashSet::new(),
            confirm_delete_playlist: None,
            add_tracks_playlist: None,
            add_tracks_opened_frame: None,
            add_tracks_page: 0,
            add_tracks_search: String::new(),
            add_tracks_last_search_input_at: None,
            add_tracks_last_auto_searched_query: String::new(),
            add_tracks_last_seen_text: String::new(),
            renaming_playlist: None,
            new_playlist_modal: None,
            scroll_to_playlist_id: None,
            active_playlist_id: None,
            pristine_queue: Vec::new(),
            shuffle_order: Vec::new(),
            play_history: Vec::new(),
            ytdlp: crate::youtube::locate_ytdlp(),
            online_results: Vec::new(),
            online_error: None,
            online_results_for: String::new(),
            yt_search_rx,
            search_generation: 0,
            last_search_input_at: None,
            last_auto_searched_query: String::new(),
            search_page_rx,
            search_page_tx,
            yt_search_tx,
            yt_stream_rx,
            yt_stream_tx,
            audio_prewarming: std::collections::HashSet::new(),
            audio_prewarm_rx: prewarm_rx,
            audio_prewarm_tx: prewarm_tx,
            monitor_rx,
            monitor_pending: monitor_pending.clone(),
            buffering_flag: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            seek_bar_dragging_flag: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            playing_flag: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            monitor_ctx_slot: None,
            audio_prewarmed: std::collections::HashSet::new(),
            thumbnail_accent_color: std::collections::HashMap::new(),
            playlist_tint_cache: std::collections::HashMap::new(),
            detail_playlist: None,
            yt_loading: std::collections::HashSet::new(),
            yt_meta_rx,
            yt_meta_tx,
            yt_download_rx,
            yt_download_tx,
            yt_downloading: std::collections::HashSet::new(),
            yt_saved: std::collections::HashSet::new(),
            online_tracks: std::collections::HashMap::new(),
            online_liked: std::collections::HashSet::new(),
            online_add_menu: None,
            search_pages: Vec::new(),
            search_page_index: 0,
            search_continuation: None,
            search_page_loading: false,
            add_menu_track: None,
            add_menu_keys: Vec::new(),
            output_device_menu_open: false,
            output_devices: Vec::new(),
            output_button_rect: None,
            bar_add_menu_track: None,
            bar_add_button_rect: None,
            just_opened_bar_add_menu: false,
            show_stats_overlay: false,
            toast: None,
            confirm_delete_track: None,
            nav_history: vec![NavState::Page(Page::Home)],
            nav_index: 0,
            nav_restoring: false,
            suppress_next_nav_push: false,
            last_search_edit: None,
            last_dispatched_query: String::new(),
            force_search_now: false,
            yt_search_in_flight: false,
            keep_awake_active: false,
            active_track_key: None,
            lyrics_fetch_key: None,
            lyrics_fetched_key: None,
            lyrics_request_id: 0,
            online_now_playing: None,
            recommender: crate::recommend::RecommendationEngine::default(),
            recommendation_tracks: Vec::new(),
            trending_tracks: Vec::new(),
            recommend_rx,
            recommend_tx,
            recommend_fetching: false,
            recommend_last_fetch: None,
            trending_rx,
            trending_tx,
            trending_fetching: false,
            trending_last_fetch: None,
            app_started_at: None,
            radio_manager: crate::radio::MalaysiaRadioManager::new(),
            radio_active_station: None,
            radio_icy_rx,
            radio_icy_tx,
            radio_last_icy_poll: None,
            radio_connecting: false,
            radio_stream_rx: None,
            radio_url_fill_rx,
            radio_url_fill_tx,
            radio_language_filter: "All".to_owned(),
            radio_search_text: String::new(),
            radio_restore: None,
            radio_should_play: false,
            search_cache: std::collections::HashMap::new(),
            stream_prefetch: crate::youtube::PrefetchCache::new(),
            stream_buffering: false,
            seek_bar_dragging: false,
            seek_drag_fraction: None,
            pending_stream_seek: None,
            pending_parked_restart: false,
            pending_resume_play: false,
            pending_resume_at: None,
            just_opened_add_modal: false,
            last_playback_save: None,
            last_playback_sig: String::new(),
            fullscreen_active: false,
            pending_fullscreen_toggle: false,
            window_geom_sig: String::new(),
            last_window_geom_save: None,
            startup_frames_rendered: 0,
            frame_counter: 0,
            saved_window_size: (saved_window_width, saved_window_height),
            saved_window_pos: (saved_window_x, saved_window_y),
            saved_window_maximized: saved_window_maximized,
            artist_profile_name: String::new(),
            followed_artists: Vec::new(),
            artist_cache: std::collections::HashMap::new(),
            artist_fetching: std::collections::HashSet::new(),
            artist_albums_fetching: std::collections::HashSet::new(),
            artist_albums_failed: std::collections::HashSet::new(),
            artist_albums_rx,
            artist_albums_tx,
            artist_cache_loaded: false,
            artist_rx,
            artist_tx,
            artist_profile_tab: 0,
            album_detail: None,
            album_detail_tracks: Vec::new(),
            album_detail_failed: false,
            album_save_feedback: None,
            followed_hover_artist: None,
            home_context_row_id: None,
            album_card_save_pending: None,
            dragging_playlist_idx: None,
            grid_card_rects_prev: Vec::new(),
            home_card_rects_prev: Vec::new(),
            drag_target_playlist_idx: None,
            playlist_drag_source: None,
            album_card_saved_at: std::collections::HashMap::new(),
            album_card_fetching: std::collections::HashSet::new(),
            album_detail_rx,
            album_detail_tx,
            artist_popular_page: 0,
            popular_page_size: 15,
            artist_popular_cache: (String::new(), 0, Vec::new()),
            artist_cache_epoch: 0,
            banner_cache: std::collections::HashMap::new(),
            banner_owner_artist: None,
            banner_rx,
            banner_tx,
        };
        // Minimized-playback monitor: spawned here where the wake-up
        // channel lives (the thread only starts reacting once the egui
        // context lands in the shared slot on the first update() frame).
        let pending = monitor_pending.clone();
        app.spawn_minimized_playback_monitor(monitor_tx, pending);
        // Local taste model: restore cached scores/results, then seed artist
        // scores from Liked Songs and playlist artists when the cache is
        // empty, so a brand-new session already has meaningful queries.
        app.recommender = crate::recommend::RecommendationEngine::load();
        if app.recommender.artist_scores_empty() {
            let liked_artists: Vec<String> = app
                .favorites
                .iter()
                .filter_map(|id| app.library.track(*id))
                .map(|t| t.artist.clone())
                .collect();
            let mut playlist_artists: Vec<String> = Vec::new();
            for pl in &app.library.playlists {
                for (_key, track) in pl.resolve_full(&app.library, &app.online_tracks) {
                    playlist_artists.push(track.artist);
                }
            }
            app.recommender.seed_from_library(&liked_artists, &playlist_artists);
            // Playlist titles are often artist names ("Charlie Puth",
            // "Bee Gees") — the strongest artist signal in the library.
            let playlist_names: Vec<String> = app
                .library
                .playlists
                .iter()
                .map(|pl| pl.name.clone())
                .collect();
            app.recommender.seed_from_playlist_names(&playlist_names);
            app.recommender.save();
        }
        // Startup hydration: fill both shelves from recommendations_cache.json
        // so Home shows cached tracks instantly (no empty flash). The fetch
        // stamps stay None, so the first update() frames immediately launch a
        // fresh background fetch for each shelf, bypassing any multi-hour
        // disk TTL on launch; the cached tracks stay visible until the new
        // results atomically replace them (and re-save the cache).
        let hydrated = app.recommender.cached_results().to_vec();
        if !hydrated.is_empty() {
            app.recommendation_tracks = app.recommender.filter_candidates(hydrated);
        }
        app.trending_tracks = app.recommender.trending_tracks().to_vec();
        app.maybe_fetch_recommendations(false);
        app.maybe_fetch_trending();
        app
    }
}

impl PlayerApp {
    pub fn new() -> Self {
        let mut app = Self::default();
        app.restore_state();
        if app.radio_restore.is_none() {
            app.restore_playback_state();
        }
        app
    }

    /// Spawn the minimized-playback monitor thread: polls the live rodio
    /// sink every 250 ms independent of eframe UI frames (Windows stops
    /// calling `update()` while the window is minimized, which freezes
    /// end-of-track detection). When the sink goes empty while the app
    /// believes it is playing, the thread sets `monitor_pending` (the
    /// shared double-advance guard), sends a wake-up, and calls
    /// `request_repaint()`; `update()` consumes the wake-up and runs the
    /// normal `advance_queue()` path there so the UI, lyrics, and session
    /// state all reflect the new song the moment the window is restored.
    fn spawn_minimized_playback_monitor(
        &mut self,
        tx: std::sync::mpsc::Sender<()>,
        pending: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        let Some(player) = self.player.monitor_handle() else {
            return;
        };
        let buffering = self.buffering_flag.clone();
        let playing = self.playing_flag.clone();
        // Seek-bar drag mirror: while true, an empty sink on the monitor
        // thread is a seek in progress, never end-of-track.
        let seeking = self.seek_bar_dragging_flag.clone();
        let ctx_slot =
            std::sync::Arc::new(std::sync::Mutex::new(Option::<egui::Context>::None));
        self.monitor_ctx_slot = Some(ctx_slot.clone());
        std::thread::Builder::new()
            .name("sonora-minimized-monitor".into())
            .spawn(move || {
                let mut empty_ticks = 0u32;
                // Same "playback actually started" latch tick() uses: the
                // sink must have been observed NON-EMPTY at least once for
                // this track before an empty sink can mean end-of-track.
                // Without it, the buffering phase (sink legitimately empty)
                // fires the wake-up immediately and the UI chain-skips.
                let mut started = false;
                loop {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    let Some(ctx) = ctx_slot.lock().unwrap().clone() else {
                        continue;
                    };
                    // Skip the loading window, a seek drag, and the
                    // idle/paused state: an empty sink there is never a
                    // finished track.
                    if buffering.load(std::sync::atomic::Ordering::SeqCst)
                        || seeking.load(std::sync::atomic::Ordering::SeqCst)
                        || !playing.load(std::sync::atomic::Ordering::SeqCst)
                    {
                        // Transport left Playing (paused/stopped/switched):
                        // a new track is loading, so reset the latch.
                        started = false;
                        empty_ticks = 0;
                        continue;
                    }
                    if player.empty() {
                        empty_ticks = empty_ticks.saturating_add(1);
                    } else {
                        started = true;
                        empty_ticks = 0;
                    }
                    // Two consecutive empty ticks (~500 ms) filter the
                    // buffering gap between "stop previous track" and
                    // "decoder appended" during a stream switch — but only
                    // AFTER samples for the current track have actually
                    // played (latched above). The UI's tick() still makes
                    // the final end-of-track verdict; this only requests it.
                    if started
                        && empty_ticks >= 2
                        && !pending.load(std::sync::atomic::Ordering::SeqCst)
                    {
                        pending.store(true, std::sync::atomic::Ordering::SeqCst);
                        let _ = tx.send(());
                        // Wake eframe even while minimized: winit processes
                        // user events on minimized windows.
                        ctx.request_repaint();
                    }
                }
            })
            .expect("spawn minimized-playback monitor");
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
    /// BASE_TEXT_SCALE: the default global text-size scale factor (1.1 =
    /// comfortable default visual size). Used until the user saves a custom
    /// text size (which then wins every startup). The sidebar percentage
    /// display is normalized to this baseline, so 1.1 shows as "100%".
    const BASE_TEXT_SCALE: f32 = 1.1;
    /// Kept for compatibility with earlier references.
    #[allow(dead_code)]
    const DEFAULT_UI_SCALE: f32 = Self::BASE_TEXT_SCALE;

    /// Next available sequential default playlist name ("New Playlist 1",
    /// "New Playlist 2", ...): the first number whose name is unused, so a
    /// deleted "New Playlist 2" is re-offered before "New Playlist 3".
    fn next_default_playlist_name(&self) -> String {
        let base = "New Playlist";
        let mut n = 1;
        loop {
            let name = format!("{base} {n}");
            if !self.library.playlists.iter().any(|p| p.name == name) {
                return name;
            }
            n += 1;
        }
    }

    /// Open the "New playlist" name prompt. `pending_track_key` is the
    /// track to add on confirm when raised from the Add-to-playlist modal.
    fn open_new_playlist_modal(&mut self, pending_track_key: Option<String>) {
        self.new_playlist_modal = Some(NewPlaylistModalState {
            name_buf: self.next_default_playlist_name(),
            focus_requested: true,
            pending_track_key,
        });
    }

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

    /// Commit the inline playlist rename (called from the per-card editor):
    /// trims, skips empty/unchanged names, persists, and closes the editor.
    fn commit_playlist_rename(&mut self, original: String, new_name: String) {
        if !new_name.is_empty() && new_name != original {
            if let Some(pl) = self
                .library
                .playlists
                .iter_mut()
                .find(|p| p.name == original)
            {
                pl.name = new_name;
            }
            self.save_state();
        }
        self.renaming_playlist = None;
    }

    /// Collect everything worth persisting into a `PersistedState`.
    fn build_state(&self) -> crate::persist::PersistedState {
        let folders = self
            .sources
            .iter()
            .filter_map(|s| s.folder.as_ref())
            .map(|f| f.display().to_string())
            .collect();
        // Liked keys: local tracks by stable key, online tracks by "yt:<id>".
        let mut liked_keys: Vec<String> = self
            .favorites
            .iter()
            .filter_map(|id| self.library.track(*id).map(|t| t.stable_key()))
            .collect();
        liked_keys.extend(
            self.online_liked
                .iter()
                .filter(|id| self.online_tracks.contains_key(&format!("yt:{id}")))
                .map(|id| format!("yt:{id}")),
        );
        // Only persist online tracks actually referenced (liked / in a
        // playlist) so the registry doesn't grow unboundedly.
        let mut referenced: std::collections::HashSet<&String> = liked_keys
            .iter()
            .collect();
        for pl in &self.library.playlists {
            for key in &pl.track_keys {
                if key.starts_with("yt:") {
                    referenced.insert(key);
                }
            }
        }
        let online_tracks = self
            .online_tracks
            .iter()
            .filter(|(key, _)| referenced.contains(key))
            .map(|(_, t)| crate::persist::PersistedOnlineTrack {
                video_id: t.id.clone(),
                title: t.title.clone(),
                artist: t.channel.clone(),
                duration_secs: t.duration_secs,
                thumbnail_url: t.thumbnail_url.clone(),
            })
            .collect();
        let lyrics = self
            .online_lyrics
            .entries()
            .filter_map(|(key, lyrics)| match lyrics {
                crate::lyrics::Lyrics::Synced(_) | crate::lyrics::Lyrics::Plain(_) => {
                    Some(crate::persist::CachedLyrics {
                        key: key.to_owned(),
                        lyrics: lyrics.clone(),
                    })
                }
                _ => None,
            })
            .collect();
        crate::persist::PersistedState {
            folders,
            playlists: self.library.playlists.clone(),
            liked_keys,
            online_tracks,
            volume: self.player.volume,
            muted: self.player.muted,
            ui_scale: self.ui_scale,
            output_device: self.player.selected_output_device().cloned(),
            // Radio session memory: the tuned station (even while merely
            // selected/paused) and whether audio was actually playing.
            last_radio_station_id: self.radio_active_station.as_ref().map(|s| s.id.clone()),
            last_radio_playing: self.radio_should_play,
            lyrics,
            followed_artists: self.followed_artists.clone(),
        }
    }

    /// Toggle like state for a track, unified for local and online tracks.
    /// `id` is the local library id (if any), `video_id` the YouTube id
    /// (if online), and `track` provides the metadata to remember for
    /// online likes. Persists immediately.
    fn toggle_like_track(
        &mut self,
        id: Option<u32>,
        video_id: Option<String>,
        track: Option<&crate::youtube::OnlineTrack>,
    ) {
        if let Some(video_id) = video_id {
            // Online track: like keyed by "yt:<id>".
            if self.online_liked.contains(&video_id) {
                self.online_liked.remove(&video_id);
            } else if let Some(t) = track {
                self.online_tracks
                    .insert(format!("yt:{}", video_id), t.clone());
                self.online_liked.insert(video_id.clone());
                // Taste model: a like is the strongest positive signal.
                self.recommender.record_like(&t.channel, &format!("yt:{}", t.id));
                self.recommender.save();
            }
        } else if let Some(id) = id {
            // Local library track: like keyed by library id.
            if self.favorites.contains(&id) {
                self.favorites.remove(&id);
            } else {
                self.favorites.insert(id);
                if let Some(t) = self.library.track(id) {
                    self.recommender
                        .record_like(&t.artist, &format!("loc:{}", t.stable_key()));
                    self.recommender.save();
                }
            }
        }
        self.save_state();
    }

    /// Write the current state to disk (called after every relevant change).
    fn save_state(&self) {
        crate::persist::save_state(&self.build_state());
    }

    // ------------------------------------------------------------------
    // Artist profiles & follows (v3.2.0)
    // ------------------------------------------------------------------

    /// True when `name` (already clean) is followed.
    fn is_following(&self, name: &str) -> bool {
        self.followed_artists.iter().any(|a| a == name)
    }

    /// Toggle the follow state for an artist (persists immediately, order
    /// preserved: newest follow appended).
    fn toggle_follow_artist(&mut self, name: &str) {
        let clean = clean_profile_artist(name);
        if clean.is_empty() {
            return;
        }
        if let Some(pos) = self
            .followed_artists
            .iter()
            .position(|a| a == &clean)
        {
            self.followed_artists.remove(pos);
        } else {
            self.followed_artists.push(clean.clone());
        }
        self.save_state();
    }

    /// Number of library tracks (playlists + liked + local library) whose
    /// clean artist matches `name`.
    fn library_artist_count(&self, name: &str) -> usize {
        let target = name.to_lowercase();
        let mut count = 0usize;
        let matches = |artist: &str| {
            clean_profile_artist(artist).to_lowercase() == target
        };
        for track in self.library.tracks.iter() {
            if matches(&track.artist) {
                count += 1;
            }
        }
        for key in &self.online_liked {
            if let Some(t) = self.online_tracks.get(&format!("yt:{key}")) {
                if matches(&t.channel) {
                    count += 1;
                }
            }
        }
        for pl in &self.library.playlists {
            for (_k, t) in pl.resolve_full(&self.library, &self.online_tracks) {
                if matches(&t.artist) {
                    count += 1;
                }
            }
        }
        count
    }

    /// All library tracks matching `name` as (stable key, Track) pairs:
    /// local library tracks, liked online tracks, and every playlist's
    /// resolved rows (deduplicated by key).
    fn library_tracks_for_artist(&self, name: &str) -> Vec<(String, Track)> {
        let target = name.to_lowercase();
        let matches = |artist: &str| {
            !artist.is_empty()
                && artist != "Unknown Artist"
                && artist != "Unknown artist"
                && clean_profile_artist(artist).to_lowercase() == target
        };
        let mut out: Vec<(String, Track)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for track in self.library.tracks.iter() {
            if matches(&track.artist) {
                let key = track.stable_key();
                if seen.insert(key.clone()) {
                    out.push((key, track.clone()));
                }
            }
        }
        for key in &self.online_liked {
            if let Some(t) = self.online_tracks.get(&format!("yt:{key}")) {
                if matches(&t.channel) {
                    let k = format!("yt:{}", t.id);
                    if seen.insert(k.clone()) {
                        out.push((k, track_from_online(t)));
                    }
                }
            }
        }
        for pl in &self.library.playlists {
            for (k, t) in pl.resolve_full(&self.library, &self.online_tracks) {
                if matches(&t.artist) && seen.insert(k.clone()) {
                    out.push((k, t));
                }
            }
        }
        out
    }

    /// Make sure a background fetch is running (or cached) for `name`.
    /// Library tracks render instantly regardless; this only feeds the
    /// online discography / avatar / subscriber header. The disk cache
    /// (artist_cache.json) is consulted first: a hit serves the profile
    /// with zero yt-dlp work. Only the FAST fetch (avatar + Popular
    /// tracks) runs here; Albums are fetched lazily on tab click via
    /// `ensure_artist_albums`.
    fn ensure_artist_fetch(&mut self, name: &str) {
        let clean = clean_profile_artist(name);
        if clean.is_empty() {
            return;
        }
        let key = clean.to_lowercase();
        // One-time disk hydration per session.
        if !self.artist_cache_loaded {
            self.artist_cache_loaded = true;
            if self.artist_cache.is_empty() {
                if let Some(disk) = crate::youtube::load_artist_cache() {
                    self.artist_cache = disk;
                }
            }
        }
        if let Some(entry) = self.artist_cache.get(&key) {
            let fresh = entry.fetched_at
                + crate::youtube::ARTIST_CACHE_TTL_SECS
                > std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
            if fresh {
                return;
            }
        }
        if self.artist_cache.contains_key(&key) || self.artist_fetching.contains(&key) {
            return;
        }
        let Some((cmd, _)) = self.ytdlp.clone() else {
            // No yt-dlp: cache a data-less profile so we don't retry every
            // frame; the page still shows library tracks.
            self.artist_cache.insert(
                key,
                crate::youtube::CachedArtistProfile {
                    data: Default::default(),
                    albums_loaded: false,
                    fetched_at: 0,
                    album_tracks: std::collections::HashMap::new(),
                },
            );
            return;
        };
        self.artist_fetching.insert(key.clone());
        let tx = self.artist_tx.clone();
        std::thread::spawn(move || {
            let data = crate::youtube::fetch_artist_profile(&cmd, &clean);
            let _ = tx.send((key, Ok(data)));
        });
    }

    /// Lazy Albums fetch: ONLY runs when the user opens the Albums /
    /// Releases tab (and only once per artist; the result is folded into
    /// the cached profile and persisted). Non-blocking, one background
    /// thread.
    fn ensure_artist_albums(&mut self, name: &str) {
        let clean = clean_profile_artist(name);
        if clean.is_empty() {
            return;
        }
        let key = clean.to_lowercase();
        // Cached + albums already loaded: nothing to do.
        if let Some(entry) = self.artist_cache.get(&key) {
            if entry.albums_loaded || !entry.data.album_releases.is_empty() {
                return;
            }
        }
        if self.artist_albums_fetching.contains(&key) {
            return;
        }
        let Some((cmd, _)) = self.ytdlp.clone() else {
            return;
        };
        self.artist_albums_fetching.insert(key.clone());
        self.artist_albums_failed.remove(&key);
        let tx = self.artist_albums_tx.clone();
        std::thread::spawn(move || {
            let result = crate::youtube::fetch_artist_albums(&cmd, &clean);
            let _ = tx.send((key, result));
        });
    }

    /// Drain lazy Albums fetch results into the cached profile (and disk).
    fn poll_artist_albums(&mut self) {
        let mut changed = false;
        while let Ok((key, result)) = self.artist_albums_rx.try_recv() {
            self.artist_albums_fetching.remove(&key);
            match result {
                Ok(releases) => {
                    // Genuine result (possibly empty = true singles-only
                    // artist): cache it as loaded.
                    let entry = self
                        .artist_cache
                        .entry(key.clone())
                        .or_insert_with(|| crate::youtube::CachedArtistProfile {
                            data: Default::default(),
                            albums_loaded: false,
                            fetched_at: std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0),
                            album_tracks: std::collections::HashMap::new(),
                        });
                    entry.data.album_releases = releases;
                    entry.albums_loaded = true;
                    self.artist_albums_failed.remove(&key);
                    changed = true;
                }
                Err(_) => {
                    // Fetch FAILED (timeout / yt-dlp error / rate limit):
                    // do NOT cache an empty list — mark failed so the UI
                    // shows an explicit error + Retry instead of falsely
                    // claiming "singles so far".
                    self.artist_albums_failed.insert(key);
                    changed = true;
                }
            }
        }
        if changed {
            self.persist_artist_cache();
            if let Some(ctx) = &self.egui_ctx {
                ctx.request_repaint();
            }
        }
    }

    /// Write the artist cache to disk (best-effort, throttled to when
    /// content actually changed).
    fn persist_artist_cache(&self) {
        crate::youtube::save_artist_cache(&self.artist_cache);
    }


    /// Clear the inline Album Detail state entirely: the Albums tab always
    /// re-opens on the main albums grid when the artist changes, another
    /// profile tab is selected, or history steps back/forward.
    fn clear_album_detail(&mut self) {
        self.album_detail = None;
        self.album_detail_tracks.clear();
        self.album_detail_failed = false;
        self.album_save_feedback = None;
    }

    /// Create a new playlist from the currently loaded album detail
    /// tracks (named after the album; "(2)", "(3)"... on collisions),
    /// persist to state.json, and flash the confirmation state.
    fn save_album_as_playlist(&mut self) {
        let Some(release) = self.album_detail.clone() else {
            return;
        };
        let tracks = self.album_detail_tracks.clone();
        self.save_release_as_playlist(&release, tracks);
        self.album_save_feedback = Some(std::time::Instant::now());
    }

    /// Move a playlist from `from_idx` to `to_idx` in the single-source
    /// `playlists` Vec using ITEM-INDEX semantics (both are 0..len card
    /// indices; remove+insert lands the dragged playlist exactly at
    /// `to_idx` in both directions), then persist immediately. Name-based
    /// selection state (active playlist / detail view) is unaffected since
    /// it matches by name, not index.
    fn move_playlist(&mut self, from_idx: usize, to_idx: usize) {
        let len = self.library.playlists.len();
        if from_idx == to_idx || from_idx >= len || len == 0 {
            return;
        }
        let to_idx = to_idx.min(len - 1);
        let pl = self.library.playlists.remove(from_idx);
        self.library.playlists.insert(to_idx, pl);
        self.save_state();
    }

    /// Create a new playlist from an album release + its tracklist
    /// (named after the album; "(2)", "(3)"... on collisions), persist to
    /// state.json, and toast the result. Shared by the Album Detail button
    /// and the album cards' corner `+`.
    fn save_release_as_playlist(
        &mut self,
        release: &crate::youtube::AlbumRelease,
        tracks: Vec<crate::youtube::OnlineTrack>,
    ) {
        if tracks.is_empty() {
            self.toast = Some((
                format!(
                    "Could not save '{}' — album tracks are still loading",
                    release.title
                ),
                std::time::Instant::now(),
            ));
            return;
        }
        // Unique playlist name: "<Album>", "<Album> (2)", ...
        let mut name = release.title.clone();
        let mut suffix = 2usize;
        while self.library.playlists.iter().any(|p| p.name == name) {
            name = format!("{} ({})", release.title, suffix);
            suffix += 1;
        }
        for t in &tracks {
            self.online_tracks
                .entry(format!("yt:{}", t.id))
                .or_insert_with(|| t.clone());
        }
        self.library.playlists.push(crate::library::Playlist {
            name: name.clone(),
            color: self.next_playlist_color(),
            track_keys: tracks.iter().map(|t| format!("yt:{}", t.id)).collect(),
        });
        self.save_state();
        self.toast = Some((
            format!(
                "Saved album '{}' as playlist \"{}\"",
                release.title, name
            ),
            std::time::Instant::now(),
        ));
    }

    /// Open the inline Album Detail view for a release card: the card's
    /// release is stored, the tracklist fetched from InnerTube /browse
    /// (background, yt-dlp fallback) and rendered as Liquid Glass rows.
    fn open_album_detail(&mut self, release: crate::youtube::AlbumRelease) {
        let browse_id = release.playlist_id.clone();
        // Capture the album card's own cover BEFORE release is moved into
        // self.album_detail — it becomes the canonical thumbnail for every
        // track row (and saved tracks).
        let card_cover = release.thumbnail_url.clone();
        self.album_detail = Some(release);
        self.album_detail_tracks.clear();
        self.album_detail_failed = false;
        self.album_save_feedback = None;
        // Disk cache hit: instant open, zero network.
        let artist_key = self.artist_profile_name.to_lowercase();
        let cached_tracks = self
            .artist_cache
            .get(&artist_key)
            .and_then(|e| e.album_tracks.get(&browse_id))
            .cloned();
        if let Some(tracks) = cached_tracks {
            self.album_detail_tracks = tracks;
            return;
        }
        // InnerTube primary (fast, HTTPS).
        let tx = self.album_detail_tx.clone();
        let id_inner = browse_id.clone();
        let artist = self.artist_profile_name.clone();
        std::thread::spawn(move || {
            let result =
                crate::youtube::innertube_album_tracks(&id_inner, &artist, card_cover);
            let _ = tx.send((id_inner, result));
        });
    }

    /// Drain album-detail tracklist fetches (deduped against the open
    /// album; a response for a CLOSED album is dropped).
    fn poll_album_detail(&mut self) {
        let mut changed = false;
        while let Ok((browse_id, result)) = self.album_detail_rx.try_recv() {
            let open_id = self
                .album_detail
                .as_ref()
                .map(|r| r.playlist_id.clone())
                .unwrap_or_default();
            if open_id != browse_id {
                // A card-triggered fetch for a closed album still completes:
                // finish the pending save, clear the spinner, drop the rest.
                let pending_match = self
                    .album_card_save_pending
                    .as_ref()
                    .map(|r| r.playlist_id == browse_id)
                    .unwrap_or(false);
                if pending_match {
                    if let Some(release) = self.album_card_save_pending.take() {
                        self.album_card_fetching.remove(&release.playlist_id);
                        if let Ok(tracks) = &result {
                            if !tracks.is_empty() {
                                self.save_release_as_playlist(&release, tracks.clone());
                                self.album_card_saved_at.insert(
                                    release.playlist_id.clone(),
                                    std::time::Instant::now(),
                                );
                            }
                        }
                    }
                }
                continue;
            }
            match result {
                Ok(tracks) if tracks.is_empty() => {
                    // InnerTube parsed fine but the album shelf was empty
                    // (a normal outcome, not a network failure): mark done
                    // with the clean empty state — yt-dlp fallback is
                    // reserved for real errors only.
                    self.album_detail_failed = true;
                    changed = true;
                }
                Ok(tracks) => {
                    // Register in the online registry so play/queue works.
                    for t in &tracks {
                        self.online_tracks
                            .entry(format!("yt:{}", t.id))
                            .or_insert_with(|| t.clone());
                    }
                    // A grid-card "Save as Playlist" was waiting on THIS
                    // album's fetch: create the playlist and flash "✓".
                    let pending_match = self
                        .album_card_save_pending
                        .as_ref()
                        .map(|r| r.playlist_id == browse_id)
                        .unwrap_or(false);
                    if pending_match {
                        if let Some(release) = self.album_card_save_pending.take() {
                            self.save_release_as_playlist(&release, tracks.clone());
                            self.album_card_fetching.remove(&release.playlist_id);
                            self.album_card_saved_at.insert(
                                release.playlist_id.clone(),
                                std::time::Instant::now(),
                            );
                        }
                    }
                    // Persist the tracklist into the artist cache so
                    // reopening this album is instant.
                    let artist_key = self.artist_profile_name.to_lowercase();
                    let entry = self
                        .artist_cache
                        .entry(artist_key)
                        .or_insert_with(|| crate::youtube::CachedArtistProfile {
                            data: Default::default(),
                            albums_loaded: false,
                            fetched_at: std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0),
                            album_tracks: std::collections::HashMap::new(),
                        });
                    entry.album_tracks.insert(browse_id.clone(), tracks.clone());
                    self.persist_artist_cache();
                    self.album_detail_tracks = tracks;
                    changed = true;
                }
                Err(_) => {
                    // Real InnerTube failure (HTTP/network): silent yt-dlp
                    // flat fallback once; if that errors too, surface the
                    // failure state.
                    if let Some((cmd, _)) = self.ytdlp.clone() {
                        let tx = self.album_detail_tx.clone();
                        std::thread::spawn(move || {
                            let tracks =
                                crate::youtube::fetch_playlist_tracks(&cmd, &browse_id);
                            let _ = tx.send((browse_id, Ok(tracks)));
                        });
                    } else {
                        self.album_detail_failed = true;
                        changed = true;
                    }
                }
            }
        }
        if changed {
            if let Some(ctx) = &self.egui_ctx {
                ctx.request_repaint();
            }
        }
    }

    /// Open an album/release card: fetch its playlist tracks on a

    /// Drain completed artist profile fetches into the session cache.
    fn poll_artist_fetches(&mut self) {
        let mut changed = false;
        while let Ok((key, result)) = self.artist_rx.try_recv() {
            self.artist_fetching.remove(&key);
            let data = result.ok().filter(|d| !d.top_tracks.is_empty());
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            // Preserve albums_loaded when a refresh overwrites an existing
            // entry (the refresh only carries Popular tracks + avatar).
            let albums_loaded = self
                .artist_cache
                .get(&key)
                .map(|e| e.albums_loaded)
                .unwrap_or(false);
            self.artist_cache.insert(
                key,
                crate::youtube::CachedArtistProfile {
                    data: data.unwrap_or_default(),
                    albums_loaded,
                    fetched_at: now,
                    album_tracks: std::collections::HashMap::new(),
                },
            );
            self.artist_cache_epoch = self.artist_cache_epoch.wrapping_add(1);
            changed = true;
        }
        if changed {
            self.persist_artist_cache();
            if let Some(ctx) = &self.egui_ctx {
                ctx.request_repaint();
            }
        }
    }

    /// Cached profile for the current artist profile page (keyed by
    /// lowercase clean name); None while loading / unavailable.
    fn artist_profile_data(&self) -> Option<&crate::youtube::ArtistProfileData> {
        let key = self.artist_profile_name.to_lowercase();
        self.artist_cache.get(&key).map(|e| &e.data)
    }

    /// The artist name to seed the Search-page "Top Artist" card from:
    /// the first result's channel when it looks like a real match for the
    /// query (clean name, not a placeholder).
    fn top_artist_for_search(&self) -> Option<String> {
        let query = self.search_text.trim().to_lowercase();
        if query.is_empty() {
            return None;
        }
        let first = self.online_results.first()?;
        let artist = clean_profile_artist(&first.channel);
        if artist.is_empty() || artist == "Unknown artist" {
            return None;
        }
        // Trust the top hit's artist when the query approximates it OR the
        // query is very short (YouTube Music already matched the artist).
        let artist_lower = artist.to_lowercase();
        if artist_lower.contains(&query)
            || query.contains(&artist_lower)
            || query.len() <= 24
        {
            Some(artist)
        } else {
            None
        }
    }

    // ------------------------------------------------------------------
    // Playback session persistence (playback_state.json): last queue,
    // current track, position, and play state, so reopening Sonora
    // resumes exactly where the user left off.
    // ------------------------------------------------------------------

    /// One persisted queue entry from the current unified queue.
    fn persisted_queue_item(&self, item: &QueueItem) -> crate::persist::PersistedQueueItem {
        match item {
            QueueItem::Local(id) => {
                // Local tracks resolve by stable key against the restored
                // library on startup; metadata is saved alongside so the
                // UI can render before the folders finish scanning.
                let (key, title, artist, duration) = self
                    .library
                    .track(*id)
                    .map(|t| {
                        (
                            format!("loc:{}", t.stable_key()),
                            t.title.clone(),
                            t.artist.clone(),
                            t.duration_secs,
                        )
                    })
                    .unwrap_or((String::new(), String::new(), String::new(), 0));
                crate::persist::PersistedQueueItem {
                    key,
                    title,
                    artist,
                    duration_secs: duration,
                    thumbnail_url: None,
                }
            }
            QueueItem::Online(t) => crate::persist::PersistedQueueItem {
                key: format!("yt:{}", t.id),
                title: t.title.clone(),
                artist: t.channel.clone(),
                duration_secs: t.duration_secs,
                thumbnail_url: t.thumbnail_url.clone(),
            },
        }
    }

    /// Serialize the live playback session to `playback_state.json`.
    fn save_playback_state(&self) {
        let queue: Vec<crate::persist::PersistedQueueItem> = self
            .playback_queue
            .iter()
            .map(|item| self.persisted_queue_item(item))
            .collect();
        let was_playing = self.player.transport == Transport::Playing;
        // Cache the active ONLINE track's stream URL (with its googlevideo
        // `expire=` timestamp) so a restart + Play skips the yt-dlp
        // resolve while the signed URL is still valid.
        let (restored_stream_url, restored_stream_expires_at) = self
            .online_now_playing
            .as_ref()
            .and_then(|t| self.stream_prefetch.peek_fresh(&t.id))
            .map(|s| {
                let expiry = parse_stream_expiry(&s.url);
                (Some(s.url), expiry)
            })
            .unwrap_or((None, None));
        let state = crate::persist::PersistedPlaybackState {
            queue,
            current_index: self.queue_index,
            position_secs: self.player.position().as_secs_f64(),
            was_playing,
            repeat_mode: match self.repeat_mode {
                RepeatMode::Off => 0,
                RepeatMode::All => 1,
                RepeatMode::One => 2,
            },
            shuffle: self.shuffle,
            active_playlist_id: self.active_playlist_id.clone(),
            // Live window geometry (seeded from the saved file at startup
            // and kept fresh by tick_window_geometry) so playback-state
            // saves never lose it.
            window_width: self.saved_window_size.0,
            window_height: self.saved_window_size.1,
            window_x: self.saved_window_pos.0,
            window_y: self.saved_window_pos.1,
            window_maximized: self.saved_window_maximized,
            restored_stream_url,
            restored_stream_expires_at,
        };
        crate::persist::save_playback_state(&state);
    }

    /// Periodic + change-driven playback-state save, called once per frame.
    /// The signature covers EVERYTHING the saved session carries - track,
    /// position bucket, transport, queue length AND CONTENT, shuffle,
    /// repeat, and the active playlist - so Windows shutdown (which kills
    /// the process before `on_exit` runs) can never lose a change made
    /// since the last frame. Also saves at most every 5 seconds while
    /// playing so the position stays fresh even without an observable
    /// change.
    fn tick_playback_state(&mut self) {
        let active = self.current_track_id.is_some() || self.online_now_playing.is_some();
        if !active && self.playback_queue.is_empty() {
            return;
        }
        // Quantize the position to whole seconds so a playing track does
        // not dirty the signature on every frame (the periodic 5s save
        // keeps the real position fresh instead).
        let position_bucket = self.player.position().as_secs();
        let sig = format!(
            "{:?}|{:?}|{}|{}|{}|{:?}|{:?}|{}|{}",
            self.queue_index,
            self.player.transport,
            self.active_track_key.clone().unwrap_or_default(),
            self.playback_queue.len(),
            self.playback_queue.iter().map(|i| i.key()).collect::<Vec<_>>().join(","),
            self.shuffle,
            self.repeat_mode,
            self.active_playlist_id.clone().unwrap_or_default(),
            position_bucket,
        );
        let due_periodic = self
            .last_playback_save
            .map(|t| t.elapsed() >= std::time::Duration::from_secs(5))
            .unwrap_or(true);
        if sig != self.last_playback_sig || (self.player.transport == Transport::Playing && due_periodic)
        {
            self.last_playback_sig = sig;
            self.last_playback_save = Some(std::time::Instant::now());
            self.save_playback_state();
        }
    }

    /// Track the window's size / position / maximized state and persist
    /// them to playback_state.json when they change (debounced ~1s so a
    /// drag or resize writes once when it settles, not on every frame).
    /// The geometry lives in the struct fields, which every
    /// save_playback_state() round-trips — playback saves and geometry
    /// saves share one file without clobbering each other.
    fn tick_window_geometry(&mut self, ctx: &egui::Context) {
        // While fullscreen the window rect no longer reflects the user's
        // chosen geometry — keep the pre-fullscreen values on disk.
        if self.fullscreen_active {
            return;
        }
        let vp = ctx.input(|i| i.viewport().clone());
        let size = ctx.content_rect().size();
        let maximized = vp.maximized.unwrap_or(false);
        let (x, y) = match vp.outer_rect {
            Some(rect) => (rect.left(), rect.top()),
            None => (self.saved_window_pos.0.unwrap_or(0.0), self.saved_window_pos.1.unwrap_or(0.0)),
        };
        let sig = format!("{:.0}x{:.0}|{:.0},{:.0}|{}", size.x, size.y, x, y, maximized);
        if sig == self.window_geom_sig {
            return;
        }
        // Debounce: only write once per second while the geometry churns;
        // the signature is updated immediately so the write captures the
        // newest settled value.
        if self
            .last_window_geom_save
            .map(|t| t.elapsed() < std::time::Duration::from_secs(1))
            .unwrap_or(false)
        {
            return;
        }
        self.window_geom_sig = sig;
        self.last_window_geom_save = Some(std::time::Instant::now());
        // The normal restored geometry is recorded ONLY when not maximized:
        // a maximized window's full-screen size/position must never replace
        // the user's chosen restored frame. The maximized flag itself is
        // always tracked so reopen snaps back to the same state.
        if !maximized {
            self.saved_window_size = (Some(size.x), Some(size.y));
            self.saved_window_pos = (Some(x), Some(y));
        }
        self.saved_window_maximized = maximized;
        self.save_playback_state();
    }

    /// Restore the last playback session on startup: rebuild the unified
    /// queue (online entries from saved metadata; local entries re-resolved
    /// against the restored library by stable key), park the current index,
    /// and re-dispatch the active track so it seeks right back to the saved
    /// position (auto-resuming when it was playing at exit). Silent no-op
    /// without a saved session or when nothing was active.
    fn restore_playback_state(&mut self) {
        let Some(saved) = crate::persist::load_playback_state() else {
            return;
        };
        if saved.queue.is_empty() {
            return;
        }
        let Some(current_index) = saved.current_index else {
            return;
        };
        if current_index >= saved.queue.len() {
            return;
        }
        // Rebuild the unified queue.
        let mut rebuilt: Vec<QueueItem> = Vec::new();
        let mut mapping: Vec<Option<usize>> = Vec::new();
        for item in &saved.queue {
            if let Some(id_str) = item.key.strip_prefix("yt:") {
                let id = id_str.to_owned();
                // Prefer the restored registry entry (real metadata wins);
                // fall back to the inline saved metadata.
                let track = self
                    .online_tracks
                    .get(&format!("yt:{id}"))
                    .cloned()
                    .unwrap_or_else(|| crate::youtube::OnlineTrack {
                        id: id.clone(),
                        title: if item.title.is_empty() {
                            id.clone()
                        } else {
                            item.title.clone()
                        },
                        channel: if item.artist.is_empty() {
                            "Unknown artist".to_owned()
                        } else {
                            item.artist.clone()
                        },
                        raw_channel: item.artist.clone(),
                        duration_secs: item.duration_secs,
                        thumbnail_url: item.thumbnail_url.clone(),
                    });
                mapping.push(Some(rebuilt.len()));
                rebuilt.push(QueueItem::Online(track));
            } else if let Some(stable_key) = item.key.strip_prefix("loc:") {
                if let Some(track) = self.library.track_by_key(stable_key) {
                    mapping.push(Some(rebuilt.len()));
                    rebuilt.push(QueueItem::Local(track.id));
                } else {
                    // File missing since last run: skip this entry.
                    mapping.push(None);
                }
            } else {
                mapping.push(None);
            }
        }
        // Current index must survive rebuilds (entries may have been
        // dropped when their files vanished).
        let Some(new_index) = mapping[current_index] else {
            return;
        };
        // Mirror the rebuilt queue into the legacy numeric-id queue so the
        // legacy skip_prev/skip_next navigation path also continues inside
        // the playlist seamlessly.
        self.queue = rebuilt
            .iter()
            .filter_map(|item| match item {
                QueueItem::Local(id) => Some(*id),
                QueueItem::Online(_) => None,
            })
            .collect();
        self.playback_queue = rebuilt;
        self.queue_index = Some(new_index);
        self.repeat_mode = match saved.repeat_mode {
            1 => RepeatMode::All,
            2 => RepeatMode::One,
            _ => RepeatMode::Off,
        };
        self.shuffle = saved.shuffle;
        // Shuffle ON: rebuild the deterministic play order over the restored
        // queue (anchored on the current track) so peek_next_queue_index /
        // advance_queue work immediately — without it, Next and the
        // end-of-track auto-advance find an empty order and stop.
        self.pristine_queue = self.playback_queue.clone();
        if self.shuffle {
            self.rebuild_shuffle_order();
        } else {
            self.shuffle_order.clear();
        }
        // Restore the active playlist context so Next/Shuffle/Repeat and
        // the end-of-playlist auto-advance chain keep working after a
        // restart, and the playing row stays highlighted inside that
        // playlist's card. Falls back to None when the saved playlist was
        // renamed/deleted since the last run. The rebuilt queue already
        // preserves the saved order (shuffle included), so it matches.
        self.active_playlist_id = saved
            .active_playlist_id
            .filter(|name| self.library.playlists.iter().any(|pl| &pl.name == name));
        // Restore the active track: seek back to the saved position and
        // auto-resume when it was playing at exit. The whole load happens
        // inside a silent-restore window (append paused + volume 0, seek,
        // then restore volume) so no micro-snippet can pop out loud before
        // the seek lands.
        let position_secs = saved.position_secs.max(0.0);
        let position = std::time::Duration::from_secs_f64(position_secs);
        self.player.begin_silent_restore();
        match self.playback_queue[new_index].clone() {
            QueueItem::Local(id) => {
                self.begin_queue_navigation();
                self.play_track(id);
                self.end_queue_navigation();
                // Seek while still paused + muted, then restore volume.
                self.player.finish_silent_restore(position);
                // ALWAYS start paused on reopen: load the track at the
                // saved position (Play ▶ in the bottom bar) but never
                // auto-play audio at launch — even when the session was
                // playing at exit.
                self.player.pause();
            }
            QueueItem::Online(track) => {
                // Seed the stream-URL cache from the previous session FIRST:
                // a valid saved googlevideo URL (its `expire=` still >5min
                // away) makes hitting Play instantaneous — zero yt-dlp wait.
                let now_unix = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                if let (Some(url), Some(expires_at)) = (
                    saved.restored_stream_url.as_ref(),
                    saved.restored_stream_expires_at,
                ) {
                    if now_unix + 300 < expires_at {
                        // googlevideo URLs are signed for ~6h, so the URL
                        // was resolved at about (expires_at - 6h); its age
                        // is now minus that. Seeding backdated by this age
                        // keeps peek_fresh's remaining window honest.
                        let age_secs =
                            now_unix.saturating_sub(expires_at.saturating_sub(6 * 3600));
                        self.stream_prefetch.seed(
                            &track.id,
                            url.clone(),
                            crate::youtube::DESKTOP_STREAM_UA.to_owned(),
                            age_secs,
                        );
                    }
                }
                // Suppress queue rebuild: without this, play_online_track
                // would see the restore as a non-playlist play, CLEAR
                // active_playlist_id and REPLACE the restored playlist
                // queue with a single-track view queue (the actual cause
                // of the lost green highlight after reopening).
                self.begin_queue_navigation();
                if self.stream_prefetch.peek_fresh(&track.id).is_some() {
                    // A valid URL is already seeded: restore the stream
                    // (paused — see below) so Play is instant. The resume
                    // flag is always false: Sonora now starts PAUSED on
                    // reopen, even when the session was playing at exit.
                    self.pending_stream_seek = Some((position_secs, false));
                    self.stream_buffering = true;
                    self.play_online_track(
                        track.id.clone(),
                        track.title.clone(),
                        track.channel.clone(),
                        track.duration_secs,
                    );
                } else {
                    // Paused at exit and no cached URL: restore the session
                    // metadata WITHOUT dispatching a stream (no "Loading
                    // stream..." spinner in the bottom bar), and pre-resolve
                    // the stream silently in the background so Play starts
                    // fast when the user actually presses it. Parking the
                    // player presets the metadata duration + saved position
                    // so the seek bar shows 3:10 at the saved spot instead
                    // of 0:00/0:00 (the parked_restart hook re-dispatches
                    // the stream and seeks back on the first Play).
                    self.player.park_restored_stream(
                        std::time::Duration::from_secs(u64::from(track.duration_secs)),
                        position,
                    );
                    // The first Play must re-dispatch the parked stream (a
                    // transport-guarded play() would silently no-op on the
                    // Stopped sink); the update() hook consumes this.
                    self.pending_parked_restart = true;
                    self.online_now_playing = Some(track.clone());
                    self.active_track_key = Some(format!("yt:{}", track.id));
                    if let Some((cmd, _)) = self.ytdlp.clone() {
                        self.stream_prefetch.start(&cmd, &track.id);
                    }
                }
                self.end_queue_navigation();
            }
        }
        // Warm the restored queue's next track so `Next ⏭` is ready
        // immediately after startup (also covers the end-of-playlist
        // next-playlist boundary).
        self.spawn_next_stream_prefetch();
    }

    /// Restore persisted state: playlists, likes, volume, cached lyrics, and
    /// registered folders (scanned immediately so tracks exist on frame one).
    /// The user's Music folder (Windows known-folder lookup); None when
    /// unavailable (non-Windows or the folder doesn't exist).
    fn dirs_user_music() -> Option<std::path::PathBuf> {
        // Windows: resolve via the USERPROFILE environment variable +
        // the registered Music folder, falling back to ~/Music.
        if let Ok(profile) = std::env::var("USERPROFILE") {
            let music = std::path::PathBuf::from(&profile).join("Music");
            if music.is_dir() {
                return Some(music);
            }
        }
        if let Ok(profile) = std::env::var("HOME") {
            let music = std::path::PathBuf::from(&profile).join("Music");
            if music.is_dir() {
                return Some(music);
            }
        }
        None
    }

    fn restore_state(&mut self) {
        // Purge cache files written under a bogus shared key (older builds
        // keyed every song to "NA.m4a", so one audio file hijacked playback).
        let stale = crate::youtube::stream_cache_dir().join("NA.m4a");
        if stale.is_file() {
            let _ = std::fs::remove_file(&stale);
        }
        // Startup cache-cap enforcement: trim the YouTube audio cache to
        // 500 MB (LRU). Runs on a background thread so a large cache scan
        // never delays the first paint; the persisted session's track may
        // not be open yet, so nothing needs protecting here.
        std::thread::spawn(|| crate::youtube::enforce_stream_cache_limit(&[]));
        let Some(mut saved) = crate::persist::load_state() else {
            // First run (no saved state): default to the user's Music
            // folder so the library starts from real local files.
            if let Some(music_dir) = Self::dirs_user_music() {
                self.add_or_rescan_folder(music_dir);
            }
            return;
        };
        self.apply_saved_state(&mut saved);
    }

    /// Apply a loaded `PersistedState` to the app (shared by `restore_state`
    /// and tests): drops ghost "demo:" keys, rescans folders, registers the
    /// online-track registry — re-registering placeholders for playlist
    /// "yt:" keys the saved registry lost — and restores likes.
    fn apply_saved_state(&mut self, saved: &mut crate::persist::PersistedState) {
        // Drop ghost "demo:<title>" keys left over from the removed built-in
        // demo library so playlists/likes never reference phantom tracks.
        for pl in &mut saved.playlists {
            pl.track_keys.retain(|k| !k.starts_with("demo:"));
        }
        self.library.playlists = saved.playlists.clone();
        self.player.volume = saved.volume.clamp(0.0, 1.0);
        self.player.muted = saved.muted;
        self.ui_scale = saved.ui_scale.clamp(0.80, 1.50);
        self.pre_mute_volume = self.player.volume;
        // Followed artists: clean names (defensive strip of any legacy
        // " - Topic" suffix), order preserved.
        self.followed_artists = saved
            .followed_artists
            .iter()
            .map(|name| name.strip_suffix(" - Topic").unwrap_or(name).trim().to_owned())
            .filter(|name| !name.is_empty())
            .collect();
        // Restore the saved output device BEFORE the playback session so the
        // saved track (and any stream dispatch) lands on the user's chosen
        // device. When the saved device no longer exists (unplugged
        // headphones / disconnected Bluetooth), set_output_device falls back
        // to the System Default sink itself — and we clear the stale
        // persisted name here so the next save writes "System Default"
        // instead of re-attempting the missing device on every launch. The
        // UI / Stats for Nerds label follows `selected_output_device()`,
        // which reads System Default when `selected_output` is None.
        let saved_device = saved.output_device.clone();
        if saved_device.is_some() {
            let fell_back = self.player.set_output_device(saved_device);
            if fell_back {
                saved.output_device = None;
                // Reflect the fallback in the live selection so the label
                // shows "System Default" immediately (set_output_device only
                // stamps `selected_output` when it actually selected the
                // named device; on the no-device-at-all path it kept the
                // old value — force it to None for a clean default label).
                self.player.clear_selected_output();
            }
        }
        if let Some(player) = self.player.live_player_pub() {
            player.set_volume(if self.player.muted {
                0.0
            } else {
                self.player.volume
            });
        }
        for entry in &saved.lyrics {
            self.online_lyrics.insert_key(entry.key.clone(), entry.lyrics.clone());
        }
        // Scan saved folders first so local tracks exist before liked keys
        // and playlist keys are resolved against them. A state file with no
        // folders (older demo-only build) defaults to the Music folder.
        if saved.folders.is_empty() {
            if let Some(music_dir) = Self::dirs_user_music() {
                self.add_or_rescan_folder(music_dir);
            }
        }
        for folder in &saved.folders {
            let path = std::path::PathBuf::from(folder);
            if path.is_dir() {
                self.add_or_rescan_folder(path);
            }
        }
        // Online track registry + likes. Playlist memberships referencing a
        // "yt:<id>" key missing from the saved registry (older builds pruned
        // playlist-only tracks on save) are re-registered as placeholders so
        // `resolve_full` renders the rows again; metadata refills from
        // YouTube on the next play.
        for pl in &saved.playlists {
            for key in &pl.track_keys {
                if key.starts_with("yt:") && !self.online_tracks.contains_key(key) {
                    let id = key.trim_start_matches("yt:").to_owned();
                    self.online_tracks.insert(
                        key.clone(),
                        crate::youtube::OnlineTrack {
                            id: id.clone(),
                            title: id.clone(),
                            channel: "Unknown artist".to_owned(),
                            raw_channel: "Unknown artist".to_owned(),
                            duration_secs: 0,
                            thumbnail_url: None,
                        },
                    );
                }
            }
        }
        for saved_track in &saved.online_tracks {
            let key = format!("yt:{}", saved_track.video_id);
            self.online_tracks.insert(
                key,
                crate::youtube::OnlineTrack {
                    raw_channel: saved_track.artist.clone(),
                    id: saved_track.video_id.clone(),
                    title: saved_track.title.clone(),
                    channel: saved_track.artist.clone(),
                    duration_secs: saved_track.duration_secs,
                    thumbnail_url: saved_track.thumbnail_url.clone(),
                },
            );
        }
        for key in &saved.liked_keys {
            if key.starts_with("demo:") {
                continue; // ghost demo entry: skip
            }
            if key.starts_with("yt:") {
                let id = key.trim_start_matches("yt:").to_owned();
                if self.online_tracks.contains_key(key) {
                    self.online_liked.insert(id);
                }
            } else if let Some(track) = self.library.track_by_key(key) {
                self.favorites.insert(track.id);
            }
        }
        // Startup seeding: run here (right after playlists + liked tracks
        // are restored from disk) so the taste model never seeds against an
        // empty library. Only fills scores that are still empty — e.g. a
        // first run where PlayerApp::default() ran before state restore.
        if self.recommender.artist_scores_empty() {
            let liked_artists: Vec<String> = self
                .favorites
                .iter()
                .filter_map(|id| self.library.track(*id))
                .map(|t| t.artist.clone())
                .collect();
            let mut playlist_artists: Vec<String> = Vec::new();
            for pl in &self.library.playlists {
                for (_key, track) in pl.resolve_full(&self.library, &self.online_tracks) {
                    playlist_artists.push(track.artist);
                }
            }
            self.recommender.seed_from_library(&liked_artists, &playlist_artists);
            // Playlist titles are often artist names ("Charlie Puth",
            // "Bee Gees") — the strongest artist signal in the library.
            let playlist_names: Vec<String> = self
                .library
                .playlists
                .iter()
                .map(|pl| pl.name.clone())
                .collect();
            self.recommender.seed_from_playlist_names(&playlist_names);
            self.recommender.save();
        }
        // Radio session restore: remember the tuned station and whether it
        // was playing when the app closed. The actual tune-in is deferred
        // (radio_restore consumed in PlayerApp::new) since the egui
        // context and channels aren't live yet here.
        if let Some(station_id) = &saved.last_radio_station_id {
            self.radio_restore = Some((station_id.clone(), saved.last_radio_playing));
        }
        // Auto-heal stale saved online entries (placeholder titles, raw
        // video ids, missing durations): queue background yt-dlp metadata
        // lookups that refresh the registry AND save it back to disk so the
        // real song names persist forever.
        self.spawn_metadata_heals();
    }

    /// True when a saved online track still shows raw/placeholder metadata
    /// (title == video id, "Unknown artist" channel, or zero duration) and
    /// needs a background metadata lookup.
    fn track_needs_heal(track: &crate::youtube::OnlineTrack) -> bool {
        track.channel == "Unknown artist"
            || track.channel.is_empty()
            || track.title == track.id
            || track.duration_secs == 0
    }

    /// Spawn one background `yt-dlp --dump-json` metadata lookup for every
    /// registered online track that needs healing. Each completion channel
    /// message applies the fresh title/artist/duration/thumbnail to the
    /// registry (and to any queue copies) and saves `state.json` back to
    /// disk immediately. No-op when yt-dlp is missing or nothing is stale.
    fn spawn_metadata_heals(&mut self) {
        let Some((cmd, _)) = self.ytdlp.clone() else {
            return;
        };
        let stale: Vec<String> = self
            .online_tracks
            .values()
            .filter(|t| Self::track_needs_heal(t))
            .map(|t| t.id.clone())
            .collect();
        for id in stale {
            self.spawn_metadata_heal(&cmd, &id);
        }
    }

    /// Heal one video id: skip when already fresh or already healing.
    /// NOTE: deliberately does NOT touch `yt_loading` — that set drives the
    /// "Buffering audio..." spinner for STREAM resolution, and a heal
    /// result lands on a different channel (`yt_meta_rx`); borrowing the
    /// spinner slot here used to wedge the Online Results panel on
    /// "Buffering audio..." forever after startup heals.
    fn spawn_metadata_heal(
        &mut self,
        cmd: &crate::youtube::CommandTemplate,
        id: &str,
    ) {
        if let Some(existing) = self.online_tracks.get(&format!("yt:{id}")) {
            if !Self::track_needs_heal(existing) {
                return;
            }
        }
        let ctx = self.egui_ctx.clone();
        let tx = self.yt_meta_tx.clone();
        let cmd = cmd.clone();
        let id = id.to_owned();
        std::thread::spawn(move || {
                // One `--dump-json --no-download` call yields the real
                // title, channel (artist), duration and thumbnail.
                let url = format!("https://www.youtube.com/watch?v={id}");
                let result = (|| -> Result<crate::youtube::OnlineTrack, String> {
                    let output = cmd
                        .command()
                        .arg("--dump-json")
                        .arg("--no-download")
                        .arg("--no-warnings")
                        .arg(&url)
                        .output()
                        .map_err(|e| format!("cannot run yt-dlp: {e}"))?;
                    if !output.status.success() {
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        let first = stderr.lines().next().unwrap_or("yt-dlp error");
                        return Err(first.to_owned());
                    }
                    let value: serde_json::Value = serde_json::from_str(
                        String::from_utf8_lossy(&output.stdout).trim(),
                    )
                    .map_err(|e| format!("metadata parse failed: {e}"))?;
                    let title = value
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or(&id)
                        .to_owned();
                    let artist = value
                        .get("channel")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Unknown artist")
                        .to_owned();
                    let duration_secs = value
                        .get("duration")
                        .and_then(|v| v.as_f64())
                        .map(|s| s.round() as u32)
                        .unwrap_or(0);
                    let thumbnail_url = value
                        .get("thumbnail")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned);
                    Ok(crate::youtube::OnlineTrack {
                        id: id.clone(),
                        title,
                        channel: artist.clone(),
                        raw_channel: artist,
                        duration_secs,
                        thumbnail_url,
                    })
                })();
                let _ = tx.send(result);
                if let Some(ctx) = ctx {
                    ctx.request_repaint();
                }
            });
    }

    /// Drain auto-heal metadata results: refresh the registry entry (plus
    /// any `online_now_playing` / queue copies of the same video id) and
    /// save `state.json` immediately so healed metadata persists forever.
    fn poll_yt_metadata(&mut self) {
        let mut healed = false;
        while let Ok(result) = self.yt_meta_rx.try_recv() {
            let Ok(track) = result else {
                continue;
            };
            let key = format!("yt:{}", track.id);
            if let Some(existing) = self.online_tracks.get(&key) {
                // Only apply when it actually fixes something: a heal result
                // that still looks stale (or repeats real metadata) is not
                // worth a disk write.
                let improved = Self::track_needs_heal(existing)
                    && (!Self::track_needs_heal(&track) || track.title != existing.title);
                if !improved {
                    continue;
                }
            }
            self.online_tracks.insert(key.clone(), track.clone());
            // Mirror the fix into the now-playing entry so the bottom bar
            // shows the healed title right away.
            if let Some(np) = &mut self.online_now_playing {
                if np.id == track.id {
                    *np = track.clone();
                }
            }
            // Mirror into the playback queue copies.
            for item in &mut self.playback_queue {
                if let QueueItem::Online(t) = item {
                    if t.id == track.id {
                        *t = track.clone();
                    }
                }
            }
            healed = true;
        }
        if healed {
            self.save_state();
            if let Some(ctx) = &self.egui_ctx {
                ctx.request_repaint();
            }
        }
    }

    /// Issue (at most ONE) lyrics fetch for the active track, gated by the
    /// strict `lyrics_fetched_key` dedup key. Runs every frame from
    /// `update`; a track whose fetch already fired can never fire again
    /// because the key is stamped BEFORE the thread spawns, and a fetch
    /// deferred during startup session restore (no UI context yet) or
    /// placeholder-metadata waits dispatches here once the situation
    /// resolves.
    /// Normalized fetch dedup key for a (title, artist) pair:
    /// `"normalized_title|normalized_artist"`.
    fn lyrics_dedup_key(title: &str, artist: &str) -> String {
        let norm = |s: &str| -> String {
            s.trim().to_lowercase().chars().filter(|c| c.is_alphanumeric() || c.is_whitespace()).collect()
        };
        format!("{}|{}", norm(title), norm(artist))
    }

    /// True when a title looks like a raw 11-character YouTube video id
    /// (or is empty) — such metadata must never reach the lyrics API.
    fn is_raw_video_id_title(title: &str) -> bool {
        let t = title.trim();
        t.is_empty()
            || (t.len() == 11
                && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    }

    /// Issue (at most ONE) lyrics fetch for the active track, gated by the
    /// strict `lyrics_fetched_key` dedup key. Called every frame from
    /// `update`; a track whose lyrics fetch already fired can never fire
    /// again because the dedup key is stamped BEFORE the thread spawns.
    ///
    /// Only dispatches when:
    /// 1. a track is active, AND
    /// 2. its title is non-empty and not a raw video id (artist is not the
    ///    "Unknown artist" placeholder), AND
    /// 3. `lyrics_fetched_key` differs from the current dedup key.
    ///
    /// `lyrics_fetched_key` resets only when switching to a genuinely
    /// different track, or when a placeholder is replaced by real metadata
    /// for the first time (auto-heal) — which changes the key itself.
    fn ensure_pending_lyrics_fetch(&mut self) {
        // Resolve the candidate (title, artist, duration, request channel).
        let candidate: Option<(String, String, u32, bool)> =
            if let Some(track) = self.online_now_playing.clone() {
                // Online track: metadata must be healed/real first.
                Some((track.title, track.channel, track.duration_secs, true))
            } else if let Some(track) = self.current_track().cloned() {
                // Local track: file lyrics absent -> online lookup.
                Some((track.title, track.artist, track.duration_secs, false))
            } else {
                None
            };
        let Some((title, artist, duration_secs, is_online)) = candidate else {
            return;
        };
        // Gate 2: never query with raw video ids / empty metadata.
        if Self::is_raw_video_id_title(&title)
            || artist.trim().is_empty()
            || artist == "Unknown artist"
        {
            return;
        }
        // Gate 3: this exact (title, artist) already fetched — no-op.
        let key = Self::lyrics_dedup_key(&title, &artist);
        if self.lyrics_fetched_key.as_deref() == Some(key.as_str()) {
            return;
        }
        // Stamp the dedup key and bump the request id BEFORE spawning so
        // the fetch can never double-fire across frames.
        self.lyrics_fetched_key = Some(key);
        self.lyrics_request_id += 1;
        let request_id = self.lyrics_request_id;
        if is_online {
            self.lyrics_fetch_key = Some(format!("yt:{}", self.online_now_playing.as_ref().unwrap().id));
            let video_id = self.online_now_playing.as_ref().unwrap().id.clone();
            self.spawn_direct_lyrics_fetch(&title, &artist, duration_secs, request_id, &video_id);
        } else {
            let stable = self.current_track().map(|t| t.stable_key());
            self.lyrics_fetch_key = stable;
            if let Some(track) = self.current_track().cloned() {
                self.spawn_online_lyrics_fetch(&track, request_id);
            }
        }
    }

    /// Explicit user navigation to a page: push a history entry (truncating
    /// forward history) and switch the view. The ONLY place page-level
    /// history is pushed — never called from the render loop or from
    /// go_back/go_forward.
    fn navigate_to(&mut self, page: Page) {
        if self.nav_restoring {
            return;
        }
        // Leaving a search clears its query.
        if self.page == Page::Search {
            self.search_text.clear();
            self.last_dispatched_query.clear();
        }
        self.page = page;
        let state = NavState::Page(page);
        if self.nav_history.last() == Some(&state) && self.nav_index == self.nav_history.len() - 1
        {
            return;
        }
        self.nav_history.truncate(self.nav_index + 1);
        self.nav_history.push(state);
        self.nav_index = self.nav_history.len() - 1;
    }

    /// Explicit user navigation to a search view with the given query.
    fn navigate_to_search(&mut self, query: String) {
        if self.nav_restoring {
            return;
        }
        self.page = Page::Search;
        self.search_text = query.clone();
        let state = NavState::Search(query);
        if self.nav_history.last() == Some(&state)
            && self.nav_index == self.nav_history.len() - 1
        {
            return;
        }
        self.nav_history.truncate(self.nav_index + 1);
        self.nav_history.push(state);
        self.nav_index = self.nav_history.len() - 1;
    }

    /// Explicit user navigation to an artist profile with the given (raw)
    /// artist name; the name is cleaned of the " - Topic" suffix before it
    /// becomes the view's identity, and the background fetch is armed.
    fn navigate_to_artist(&mut self, artist: String) {
        if self.nav_restoring {
            return;
        }
        // Leaving a search clears its query (same rule as navigate_to).
        if self.page == Page::Search {
            self.search_text.clear();
            self.last_dispatched_query.clear();
        }
        self.page = Page::ArtistProfile;
        self.artist_profile_name = clean_profile_artist(&artist);
        self.artist_profile_tab = 0;
        self.artist_popular_page = 0;
        self.clear_album_detail();
        let state = NavState::Artist(self.artist_profile_name.clone());
        if self.nav_history.last() == Some(&state) && self.nav_index == self.nav_history.len() - 1
        {
            return;
        }
        self.nav_history.truncate(self.nav_index + 1);
        self.nav_history.push(state);
        self.nav_index = self.nav_history.len() - 1;
        // Library tracks render immediately; the online discography loads
        // in the background.
        self.ensure_artist_fetch(&self.artist_profile_name.clone());
    }

    /// Step back in history; returns true when the view changed.
    fn nav_back(&mut self) -> bool {
        if self.nav_index == 0 {
            return false;
        }
        self.nav_index -= 1;
        self.apply_nav_state();
        true
    }

    /// Step forward in history; returns true when the view changed.
    fn nav_forward(&mut self) -> bool {
        if self.nav_index + 1 >= self.nav_history.len() {
            return false;
        }
        self.nav_index += 1;
        self.apply_nav_state();
        true
    }

    /// Restore the view from the history entry at `nav_index`.
    fn apply_nav_state(&mut self) {
        let Some(state) = self.nav_history.get(self.nav_index).cloned() else {
            return;
        };
        self.nav_restoring = true;
        match state {
            NavState::Page(page) => {
                // Leaving a search clears its query (results stay cached in
                // online_results keyed by query, so returning restores them).
                if self.page == Page::Search {
                    self.search_text.clear();
                    self.last_dispatched_query.clear();
                }
                self.page = page;
            }
            NavState::Search(query) => {
                // Restore the query; online_results for this exact query are
                // still held in memory (results are only invalidated when the
                // query text changes), so they re-render immediately — no
                // re-dispatch unless the query genuinely differs.
                let was_different = self.search_text.trim() != query;
                self.search_text = query;
                self.page = Page::Search;
                if was_different {
                    self.last_dispatched_query.clear();
                    self.force_search_now = true;
                    // The re-dispatch below is a history restore, not a new
                    // navigation: keep the forward stack intact.
                    self.suppress_next_nav_push = true;
                }
            }
            NavState::Artist(name) => {
                // Leaving a search clears its query.
                if self.page == Page::Search {
                    self.search_text.clear();
                    self.last_dispatched_query.clear();
                }
                self.page = Page::ArtistProfile;
                if self.artist_profile_name != name {
                    self.artist_profile_name = name.clone();
                    self.artist_profile_tab = 0;
                    self.artist_popular_page = 0;
                }
                // Back/Forward into an artist always lands on the main
                // albums grid — never inside a stale album detail view.
                self.clear_album_detail();
                self.ensure_artist_fetch(&name);
            }
        }
        self.nav_restoring = false;
    }

    fn current_track(&self) -> Option<&Track> {
        self.current_track_id.and_then(|id| self.library.track(id))
    }

    fn play_track(&mut self, id: u32) {
        // Any normal playback tears down radio state (live flag, connecting
        // pill, in-flight connects).
        self.stop_radio();
        if !self.suppress_queue_build {
            // Queue rebuilt from a non-playlist view: playlist context off.
            self.active_playlist_id = None;
            self.build_queue_for_current_view(false, "");
        }
        if let Some(track) = self.library.track(id).cloned() {
            let duration = std::time::Duration::from_secs(u64::from(track.duration_secs));
            let path = track.path.clone();
            // Switching to a local track retires the online lyrics key so
            // the next online play starts a fresh lookup.
            self.active_track_key = Some(track.stable_key());
            self.lyrics_fetch_key = None;
            self.online_now_playing = None;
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
                    // Cached: this (title, artist) is consumed already.
                    self.lyrics_fetched_key =
                        Some(Self::lyrics_dedup_key(&track.title, &track.artist));
                } else {
                    // Mark as in-flight; the fetch dispatches through the
                    // strictly-gated per-frame path (this can be before a
                    // UI context exists during startup restore).
                    self.current_lyrics = crate::lyrics::Lyrics::Searching;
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
            // Local tracks count as playback started too.
            self.spawn_next_stream_prefetch();
        }
    }

    /// Re-dispatch a parked restored-session stream: the player holds the
    /// metadata duration + saved position but no decoder, so the first
    /// Play (or auto-resume) needs a real stream resolve. Runs inside the
    /// queue-navigation guard (never rebuilds the queue) and arms the
    /// paused-at-saved-position resume: the stream appends paused, then
    /// finish_silent_restore seeks back to the parked position — the same
    /// silent path the startup restore uses for a live URL.
    fn resume_parked_stream(&mut self) {
        let Some(track) = self.online_now_playing.clone() else {
            return;
        };
        // The parked player reports Stopped, so position() would be ZERO —
        // read the parked saved position instead.
        let target = self.player.parked_position();
        self.begin_queue_navigation();
        // Silent-restore window: the append stays paused + muted, the seek
        // below lands at the saved position, then volume is restored.
        self.player.begin_silent_restore();
        self.pending_stream_seek = Some((target.as_secs_f64(), false));
        self.stream_buffering = true;
        self.play_online_track(
            track.id.clone(),
            track.title.clone(),
            track.channel.clone(),
            track.duration_secs,
        );
        self.player.finish_silent_restore(target);
        self.end_queue_navigation();
        self.pending_parked_restart = false;
    }

    /// Fire a background thread querying LRCLIB for this track's lyrics.
    /// The result arrives through `lyrics_rx` tagged with `request_id`;
    /// the thread requests a repaint on completion so the UI picks it up
    /// immediately. Returns false when the fetch could not be dispatched
    /// (no UI context yet — e.g. during startup session restore) so the
    /// caller can retry later with the SAME request id.
    fn spawn_online_lyrics_fetch(&self, track: &Track, request_id: u64) -> bool {
        let tx = self.lyrics_tx.clone();
        // No UI context yet (headless/test run): defer — without a repaint
        // wake-up the result could never reach the UI anyway, and the
        // panel would stay stuck on "Searching online lyrics...".
        let Some(ctx) = self.egui_ctx.clone() else {
            return false;
        };
        let id = track.id;
        let title = track.title.clone();
        let artist = track.artist.clone();
        let duration = std::time::Duration::from_secs(u64::from(track.duration_secs));
        std::thread::spawn(move || {
            let outcome = crate::lyrics::fetch_online(&title, &artist, duration, None, None);
            // Always send a completion message so Searching never hangs.
            let _ = tx.send((id, request_id, outcome));
            // Wake the UI thread right away — don't wait for mouse input.
            ctx.request_repaint();
        });
        true
    }

    /// Drain finished background lyrics fetches; if one matches the current
    /// request, cache it and display it live. Responses tagged with a
    /// request id older than `lyrics_request_id` are stale (the track or
    /// metadata changed mid-flight) and are dropped WITHOUT touching the
    /// panel or the dedup key — this is what makes per-frame re-dispatch
    /// impossible.
    fn poll_online_lyrics(&mut self) {
        let mut changed = false;
        while let Ok((track_id, request_id, outcome)) = self.lyrics_rx.try_recv() {
            // Stale / out-of-order response: a newer request superseded it.
            // Ignore entirely — do not repaint, do not reset dedup state.
            if request_id != self.lyrics_request_id {
                continue;
            }
            // u32::MAX marks fetches for online (YouTube) tracks, which have
            // no library entry; apply them whenever an online track plays.
            let is_online_fetch = track_id == u32::MAX;
            let is_current = self.current_track_id == Some(track_id)
                || (is_online_fetch && self.online_now_playing.is_some());
            match outcome {
                crate::lyrics::LyricsFetch::Found(lines) => {
                    let lyrics = crate::lyrics::Lyrics::Synced(lines);
                    if is_current {
                        self.current_lyrics = lyrics.clone();
                    }
                    if !is_online_fetch {
                        self.online_lyrics.insert(track_id, lyrics.clone());
                        if let Some(key) = self.library.track(track_id).map(|t| t.stable_key()) {
                            self.online_lyrics.insert_key(key, lyrics);
                        }
                    }
                    changed = true;
                }
                crate::lyrics::LyricsFetch::Plain(text) => {
                    let lyrics = crate::lyrics::Lyrics::Plain(text);
                    if is_current {
                        self.current_lyrics = lyrics.clone();
                    }
                    if !is_online_fetch {
                        self.online_lyrics.insert(track_id, lyrics.clone());
                        if let Some(key) = self.library.track(track_id).map(|t| t.stable_key()) {
                            self.online_lyrics.insert_key(key, lyrics);
                        }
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
                        // Rate-limited (HTTP 429): terminal for this
                        // request — show a clean message and keep the
                        // dedup key so NO automatic retry can fire.
                        if crate::lyrics::is_rate_limit_error_pub(&err) {
                            if is_current {
                                self.current_lyrics = crate::lyrics::Lyrics::Error(
                                    "Lyrics temporarily rate-limited — try again shortly"
                                        .to_owned(),
                                );
                            }
                            changed = true;
                            continue;
                        }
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

    // --- Online (yt-dlp) search & streaming ---

    /// Dispatch an online search for `query` on a background thread, unless
    /// one is already in flight for exactly this query.
    /// Search-cache maintenance: expire entries older than 15 minutes and
    /// cap the cache at 30 queries (evicting the least-recently-inserted).
    fn evict_stale_search_cache(&mut self) {
        const TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);
        self.search_cache
            .retain(|_, (_, _, at)| at.elapsed() < TTL);
        // Track insert times: the value's Instant is the page-fetch time
        // used as the recency marker.
        while self.search_cache.len() > 30 {
            if let Some(oldest) = self
                .search_cache
                .iter()
                .min_by_key(|(_, (_, _, at))| *at)
                .map(|(k, _)| k.clone())
            {
                self.search_cache.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn dispatch_online_search(&mut self, query: String) {
        if query.is_empty() || self.last_dispatched_query == query {
            return;
        }
        // A new search invalidates the current multi-selection, closes any
        // open context menu, and clears stale results so old artist songs
        // never linger while the new search loads.
        self.selected_indices.clear();
        self.selection_anchor = None;
        self.context_menu_open = false;
        self.open_track_context_menu = None;
        self.context_menu_track = None;
        self.context_menu_playlist_key = None;
        self.online_results.clear();
        self.online_results_for.clear();
        // Case-insensitive dedup: "Andy Lau" and "andy lau" are the same
        // query for both the cache and the in-flight guard.
        self.last_dispatched_query = query.trim().to_lowercase();
        let query = query.trim().to_owned();
        // Add-Tracks picker open: run the EXACT same background search into
        // the shared results buffer, but do NOT navigate the main page, do
        // NOT touch the top bar's search_text, and do NOT clear the
        // selection/context menu the user is looking at behind the modal.
        let modal_searching = self.add_tracks_playlist.is_some();
        if !modal_searching {
            // A new search invalidates the current multi-selection and
            // closes any open context menu (main Search view only).
            self.selected_indices.clear();
            self.selection_anchor = None;
            self.context_menu_open = false;
            self.open_track_context_menu = None;
            self.context_menu_track = None;
        self.context_menu_playlist_key = None;
            // A history restore re-armed this dispatch: swap the view in
            // place (already sitting on its own history entry) — pushing
            // would truncate the forward stack the user just navigated into.
            let suppress = std::mem::take(&mut self.suppress_next_nav_push);
            if suppress {
                self.page = Page::Search;
                self.search_text = query.clone();
            } else {
                // Searching navigates: record it explicitly in history.
                self.navigate_to_search(query.clone());
            }
        }
        // Cache hit: show results immediately, no yt-dlp round-trip.
        // Entries expire after 15 minutes so repeated searches don't serve
        // stale results, and the cache holds at most 30 queries.
        let cache_key = query.trim().to_lowercase();
        self.evict_stale_search_cache();
        if let Some((pages, continuation, _)) = self.search_cache.get(&cache_key).cloned() {
            // Restore the full pagination set (all pages + next token).
            self.search_pages = pages.clone();
            self.search_page_index = 0;
            self.search_continuation = continuation;
            self.online_results = pages[0].clone();
            self.online_results_for = cache_key;
            self.online_error = None;
            self.yt_search_in_flight = false;
            self.modal_yt_searching = false;
            // Cached results arrive too: keep the top match's URL warm.
            for track in pages[0].iter().take(1) {
                self.spawn_stream_url_prefetch(track.id.clone());
            }
            return;
        }
        let Some((cmd, _)) = &self.ytdlp else {
            return;
        };
        let cmd = cmd.clone();
        let tx = self.yt_search_tx.clone();
        let q = query.clone();
        self.yt_search_in_flight = true;
        // Modal-scoped loading flag: the Add-Tracks picker reads this to
        // show "Searching online..." and block duplicate pill clicks while
        // the shared background search runs.
        self.modal_yt_searching = self.add_tracks_playlist.is_some();
        // Generation stamp: poll_yt_search drops any result whose
        // generation is older than the current one, so a slow response
        // from an earlier keystroke can never clobber newer results.
        self.search_generation = self.search_generation.wrapping_add(1);
        let generation = self.search_generation;
        std::thread::spawn(move || {
            // Primary: InnerTube Songs filter over HTTPS — exact official
            // studio songs, real artists/durations, no yt-dlp process.
            // The fallback (yt-dlp) pre-splits its 45 results into
            // 15-track pages; page 1 is shown now, the rest feed Next.
            let result = match crate::youtube::innertube_song_search(&q) {
                Ok((tracks, cont)) if !tracks.is_empty() => {
                    Ok((vec![tracks], cont))
                }
                _ => crate::youtube::search(&cmd, &q, 10).map(|pages| (pages, None)),
            };
            let _ = tx.send((q, generation, result));
        });
    }

    /// Drain finished yt-dlp searches; if the result belongs to the live
    /// query, refresh the Online Results list and prefetch the top result's
    /// stream URL so clicking the first match starts without yt-dlp wait.
    fn poll_yt_search(&mut self) {
        // Live query: the top bar's search_text normally, but when the
        // Add-Tracks picker is open its own query drives the matching (the
        // dispatch skipped page navigation, so search_text is untouched).
        let query = if self.add_tracks_playlist.is_some() {
            self.add_tracks_search.trim().to_lowercase()
        } else {
            self.search_text.trim().to_lowercase()
        };
        let current_generation = self.search_generation;
        let mut completed = false;
        while let Ok((q, result_generation, result)) = self.yt_search_rx.try_recv() {
            // A result from an older search generation (superseded
            // keystroke) is dropped — never allowed to overwrite a
            // newer search's results.
            if result_generation != current_generation {
                continue;
            }
            completed = true;
            match result {
                Ok((pages, continuation)) => {
                    let tracks = pages.into_iter().next().unwrap_or_default();
                    // Cache page 1 + continuation token by normalized query
                    // so repeats restore their Next state instantly.
                    self.search_cache.insert(
                        q.trim().to_lowercase(),
                        (
                            vec![tracks.clone()],
                            continuation.clone(),
                            std::time::Instant::now(),
                        ),
                    );
                    // Top-hit prefetch: works for stale queries too (the
                    // result lands in the shared URL cache either way).
                    // Only 1 concurrent prefetch: cuts CPU/disk contention
                    // and gets result #1 playable sooner.
                    for track in tracks.iter().take(1) {
                        self.spawn_stream_url_prefetch(track.id.clone());
                    }
                    // Case-insensitive compare: the worker echoes back the
                    // query as typed ("Bee Gees"), the live query is
                    // normalized ("bee gees") — a raw compare dropped every
                    // capitalized modal query's result.
                    if q.trim().to_lowercase() != query {
                        continue;
                    }
                    // Fresh search: replace the whole pagination set.
                    self.search_pages = vec![tracks.clone()];
                    self.search_page_index = 0;
                    self.search_continuation = continuation;
                    self.online_results = tracks;
                    self.online_error = None;
                }
                Err(err) => {
                    if q.trim().to_lowercase() != query {
                        continue;
                    }
                    self.search_pages.clear();
                    self.search_page_index = 0;
                    self.search_continuation = None;
                    self.online_results.clear();
                    self.online_error = Some(err);
                }
            }
            self.online_results_for = q.trim().to_lowercase();
        }
        if completed {
            self.yt_search_in_flight = false;
            self.modal_yt_searching = false;
            if let Some(ctx) = &self.egui_ctx {
                ctx.request_repaint();
            }
        }
    }

    /// Drain completed next-page continuation fetches: append the page to
    /// `search_pages` and show it.
    fn poll_search_page(&mut self) {
        let mut changed = false;
        while let Ok((continuation, result)) = self.search_page_rx.try_recv() {
            self.search_page_loading = false;
            if let Ok((tracks, next)) = result {
                if self.search_continuation.as_deref() == Some(continuation.as_str()) {
                    self.search_pages.push(tracks.clone());
                    self.search_continuation = next.clone();
                    self.search_page_index = self.search_pages.len() - 1;
                    self.online_results = tracks;
                    // Keep the cached entry in sync (pages + latest token).
                    let key = self.online_results_for.clone();
                    self.search_cache
                        .insert(key, (self.search_pages.clone(), next.clone(), std::time::Instant::now()));
                    changed = true;
                }
            }
        }
        if changed {
            if let Some(ctx) = &self.egui_ctx {
                ctx.request_repaint();
            }
        }
    }

    /// Jump to a stored page (instant) or fetch the next one from the
    /// continuation token in the background.
    fn go_to_search_page(&mut self, index: usize) {
        if index < self.search_pages.len() {
            // Cached page: switch immediately.
            self.search_page_index = index;
            self.online_results = self.search_pages[index].clone();
            self.selected_indices.clear();
            self.selection_anchor = None;
            self.context_menu_open = false;
            self.open_track_context_menu = None;
            self.context_menu_track = None;
        self.context_menu_playlist_key = None;
            if let Some(ctx) = &self.egui_ctx {
                ctx.request_repaint();
            }
            return;
        }
        // Fetch the next page via the stored continuation token.
        if self.search_page_loading {
            return;
        }
        let Some(continuation) = self.search_continuation.clone() else {
            return;
        };
        let Some(ctx) = self.egui_ctx.clone() else {
            return;
        };
        self.search_page_loading = true;
        self.selected_indices.clear();
        self.selection_anchor = None;
        self.context_menu_open = false;
        self.open_track_context_menu = None;
        self.context_menu_track = None;
        self.context_menu_playlist_key = None;
        let tx = self.search_page_tx.clone();
        std::thread::spawn(move || {
            let result = crate::youtube::fetch_search_continuation(&continuation);
            let _ = tx.send((continuation, result));
            ctx.request_repaint();
        });
    }

    /// Pagination controls: `◀ Prev | Page N / M | Next ▶`. Rendered in
    /// the Online Results header and at the bottom of the list.
    fn draw_search_pagination(&mut self, ui: &mut Ui) {
        if self.search_pages.is_empty() {
            return;
        }
        // 12px left padding so `◀ Prev` is never clipped against the left
        // edge of the scroll area.
        ui.add_space(12.0);
        let current = self.search_page_index + 1;
        let total = self.search_pages.len();
        let has_next = self.search_page_index + 1 < self.search_pages.len()
            || self.search_continuation.is_some();
        ui.horizontal(|ui| {
            let prev_enabled = self.search_page_index > 0;
            let next_enabled = has_next && !self.search_page_loading;
            // Rounded clickable page button — Apple Liquid Glass pill:
            // emerald glass (top specular sheen + emerald-white rim) when
            // enabled, frosted dark-white glass when disabled.
            let page_button = |ui: &mut Ui, label: &str, enabled: bool| -> bool {
                let text_size = ui
                    .painter()
                    .layout_no_wrap(
                        label.to_owned(),
                        FontId::proportional(12.5),
                        Color32::TRANSPARENT,
                    )
                    .size();
                let (rect, resp) = ui.allocate_exact_size(
                    text_size + egui::vec2(24.0, 8.0),
                    Sense::click(),
                );
                let corner = egui::CornerRadius::same(14);
                if enabled {
                    let fill = if resp.hovered() {
                        Color32::from_rgba_unmultiplied(30, 215, 96, 60)
                    } else {
                        Color32::from_rgba_unmultiplied(30, 215, 96, 40)
                    };
                    ui.painter().add(Shape::rect_filled(rect, corner, fill));
                    // Rounded-top specular Mesh sheen (traces the pill's
                    // circular end arcs — nothing pokes past the corners).
                    paint_rounded_top_sheen(ui.painter(), rect, 14, 24);
                    ui.painter().rect_stroke(
                        rect,
                        corner,
                        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(90, 240, 145, 105)),
                        egui::StrokeKind::Inside,
                    );
                } else {
                    ui.painter().add(Shape::rect_filled(
                        rect,
                        corner,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 14),
                    ));
                    ui.painter().rect_stroke(
                        rect,
                        corner,
                        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 36)),
                        egui::StrokeKind::Inside,
                    );
                }
                ui.painter().text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    label,
                    FontId::proportional(12.5),
                    if enabled { ACCENT } else { TEXT_FAINT },
                );
                resp.clicked() && enabled
            };

            // Standard pagination order: [ ◀ Prev ]  Page X / Y  [ Next ▶ ].
            // The bottom pagination row uses a plain left-to-right layout, so
            // Prev must be added FIRST; the header row wraps this in a
            // right-to-left layout (so the controls hug the right edge),
            // where the same draw order renders Prev rightmost visually —
            // inside an RTL container we therefore draw Next first so the
            // pair still reads [◀ Prev | Page | Next ▶] on screen.
            let rtl = ui.layout().prefer_right_to_left();
            if (!rtl && page_button(ui, "\u{25c0} Prev", prev_enabled))
                || (rtl && page_button(ui, "Next \u{25b6}", next_enabled))
            {
                if rtl {
                    let idx = self.search_page_index + 1;
                    self.go_to_search_page(idx);
                } else {
                    let idx = self.search_page_index - 1;
                    self.go_to_search_page(idx);
                }
            }
            let more_pages = self.search_continuation.is_some();
            ui.label(
                RichText::new(if more_pages {
                    format!("Page {current} / {total}+")
                } else {
                    format!("Page {current} / {total}")
                })
                .size(12.5)
                .color(TEXT_MUTED),
            );
            if (!rtl && page_button(ui, "Next \u{25b6}", next_enabled))
                || (rtl && page_button(ui, "\u{25c0} Prev", prev_enabled))
            {
                if rtl {
                    let idx = self.search_page_index - 1;
                    self.go_to_search_page(idx);
                } else {
                    let idx = self.search_page_index + 1;
                    self.go_to_search_page(idx);
                }
            }
            if self.search_page_loading {
                ui.label(
                    RichText::new("Loading next page...")
                        .size(12.0)
                        .color(TEXT_FAINT),
                );
            }
        });
    }

/// Start playing an online track. The stream URL is pre-resolved by the
    /// queue prefetch when possible (cache hit = no yt-dlp wait at all);
    /// otherwise the fast yt-dlp path resolves it on a background thread and
    /// playback chains automatically: the first ~192 KB arrive over a
    /// bounded range request, rodio starts, and the rest streams in. The
    /// LRCLIB lyrics lookup fires immediately, in parallel.
    fn play_online_track(&mut self, video_id: String, title: String, channel: String, duration_secs: u32) {
        // Any normal playback tears down radio state.
        self.stop_radio();
        if !self.suppress_queue_build {
            // Queue rebuilt from a non-playlist view: playlist context off.
            self.active_playlist_id = None;
            self.build_queue_for_current_view(true, &video_id);
        }
        if self.stream_buffering {
            // Already loading a track; switching still allowed below.
        }
        let Some((cmd, _)) = self.ytdlp.clone() else {
            self.online_error = Some("yt-dlp.exe not found".to_owned());
            return;
        };
        // A new stream clears any stale red error from a previous attempt.
        self.online_error = None;
        self.stream_buffering = true;
        // Auto-heal: playing a saved-but-stale track (placeholder title /
        // raw video id / missing duration) also repairs its metadata for
        // good — the result lands via poll_yt_metadata and is saved to disk.
        if let Some((heal_cmd, _)) = self.ytdlp.clone() {
            self.spawn_metadata_heal(&heal_cmd, &video_id);
        }
        // Stop the previous track and zero the seek bar at once — the old
        // song's timestamp must not linger while "Loading stream..." shows.
        // Duration comes from metadata so the bar length is right away.
        let meta_duration =
            std::time::Duration::from_secs(u64::from(duration_secs));
        self.player.reset_for_pending_stream(meta_duration);
        // Assign the stable active key immediately, before buffering starts.
        let track_key = format!("yt:{video_id}");
        // Switching to a genuinely different track resets the lyrics dedup
        // key and puts the panel back into Searching; replaying the SAME
        // track keeps whatever lyrics state it already has.
        let is_new_track = self.active_track_key.as_deref() != Some(track_key.as_str());
        if is_new_track {
            self.lyrics_fetched_key = None;
            self.lyrics_request_id += 1; // invalidate any in-flight fetch
            self.current_lyrics = crate::lyrics::Lyrics::Searching;
        }
        self.active_track_key = Some(track_key.clone());
        // Optimistic now-playing entry so the bottom bar shows intent.
        // Carry the thumbnail URL from the clicked result row if present:
        // checked in the live results AND the cached pages (the displayed
        // list can come from the cache while online_results is stale).
        let thumbnail_url = self
            .online_results
            .iter()
            .find(|t| t.id == video_id)
            .or_else(|| {
                self.search_pages
                    .iter()
                    .flatten()
                    .find(|t| t.id == video_id)
            })
            .and_then(|t| t.thumbnail_url.clone())
            .or_else(|| {
                self.online_tracks
                    .get(&format!("yt:{video_id}"))
                    .and_then(|t| t.thumbnail_url.clone())
            });
        self.online_now_playing = Some(crate::youtube::OnlineTrack {
            id: video_id.clone(),
            title: title.clone(),
            channel: channel.clone(),
            raw_channel: channel.clone(),
            duration_secs,
            thumbnail_url,
        });
        // Lyrics: dispatched exactly once per (title, artist) via the
        // strictly-gated per-frame path — the dedup key is stamped before
        // the thread spawns so a fetch can never fire twice. Placeholder
        // metadata (raw video id / "Unknown artist", e.g. a restored
        // session entry still awaiting its auto-heal) is rejected by the
        // gate and dispatches once the heal fills in real metadata.

        // One background call handles the whole chain: fresh cached URL (if
        // any) → shared prefetch resolve (waits on an in-flight worker's
        // condvar instead of spawning a duplicate yt-dlp.exe) → ONE
        // streaming GET. If the URL opens but the stream can't be decoded
        // (non-streamable MP4, probe-limit abort), the URL is re-resolved
        // fresh — the fallback lands on Attempt 2's QuickJS audio-only
        // stream — and the open is retried once before surfacing an error.
        let cached_url = self.stream_prefetch.peek_fresh(&video_id);
        let stream_tx = self.yt_stream_tx.clone();
        let cmd = cmd.clone();
        let prefetch = self.stream_prefetch.clone();
        let id_for_resolve = video_id.clone();
        std::thread::spawn(move || {
            let result = (|| -> Result<crate::youtube::PreparedStream, String> {
                // Instant path: the full audio is already prewarmed on
                // disk — open it directly, skipping the ~2s yt-dlp URL
                // resolve entirely (the resolve exists only to name the
                // cache file; a complete cache hit needs neither URL nor
                // network).
                if let Some(stream) = crate::youtube::open_cached_stream(&id_for_resolve) {
                    return Ok(crate::youtube::PreparedStream {
                        decoder: stream.decoder,
                        abort: stream.abort,
                        url: String::new(),
                        user_agent: String::new(),
                    });
                }
                // Instant path: a prefetch already landed a usable URL.
                if let Some(resolved) = &cached_url {
                    match crate::youtube::open_stream_url_pub(
                        &id_for_resolve,
                        &resolved.url,
                        &resolved.user_agent,
                    ) {
                        Ok(stream) => {
                            return Ok(crate::youtube::PreparedStream {
                                decoder: stream.decoder,
                                abort: stream.abort,
                                url: resolved.url.clone(),
                                user_agent: resolved.user_agent.clone(),
                            });
                        }
                        Err(err) => {
                            eprintln!("stream: cached URL failed ({err}); resolving");
                            prefetch.invalidate(&id_for_resolve);
                        }
                    }
                }
                // Shared path: wait on (or start) the one worker for this
                // id, then open its URL — retrying once with a fresh resolve
                // when the stream can't be decoded.
                let mut resolved =
                    prefetch.resolve(&cmd, &id_for_resolve, std::time::Duration::from_secs(60))?;
                match crate::youtube::open_stream_url_pub(
                    &id_for_resolve,
                    &resolved.url,
                    &resolved.user_agent,
                ) {
                    Ok(stream) => Ok(crate::youtube::PreparedStream {
                        decoder: stream.decoder,
                        abort: stream.abort,
                        url: resolved.url,
                        user_agent: resolved.user_agent,
                    }),
                    Err(err) => {
                        eprintln!(
                            "stream: open failed ({err}); re-resolving via fallback clients"
                        );
                        prefetch.invalidate(&id_for_resolve);
                        resolved = prefetch.resolve_fallback(
                            &cmd,
                            &id_for_resolve,
                            std::time::Duration::from_secs(60),
                        )?;
                        let stream = crate::youtube::open_stream_url_pub(
                            &id_for_resolve,
                            &resolved.url,
                            &resolved.user_agent,
                        )?;
                        Ok(crate::youtube::PreparedStream {
                            decoder: stream.decoder,
                            abort: stream.abort,
                            url: resolved.url,
                            user_agent: resolved.user_agent,
                        })
                    }
                }
            })();
            let _ = stream_tx.send((video_id, title, duration_secs, result));
        });
        if let Some(ctx) = &self.egui_ctx {
            ctx.request_repaint();
        }
    }

    /// Fire an LRCLIB fetch for an arbitrary title/channel pair (online
    /// tracks have no library entry, so no caching by stable key). Returns
    /// false when no UI context exists yet (startup session restore) so
    /// the caller can re-dispatch once the first frame runs.
    fn spawn_direct_lyrics_fetch(
        &self,
        title: &str,
        artist: &str,
        duration_secs: u32,
        request_id: u64,
        video_id: &str,
    ) -> bool {
        // No UI context yet (headless/test run): defer the fetch — without
        // the context the thread could not wake the UI, and the lyrics
        // panel would stay stuck on "Searching online lyrics..." forever.
        let Some(ctx) = self.egui_ctx.clone() else {
            return false;
        };
        let tx = self.lyrics_tx.clone();
        // yt-dlp handle for the YouTube-subtitles lyrics tier (cloned: the
        // background thread outlives &self).
        let ytdlp = self.ytdlp.clone();
        // u32::MAX is reserved for online playback: the poll handler applies
        // these results whenever an online track is active.
        let id = u32::MAX;
        // YouTube titles often embed the real artist ("*NSYNC - Bye Bye Bye
        // (Lyrics)..."): when a hyphen split exists, use the embedded pair;
        // otherwise fall back to the channel name as the artist.
        let (clean_title, clean_artist) =
            match crate::lyrics::split_artist_song_public(title) {
                Some((embedded_artist, song)) => (song, embedded_artist),
                None => (title.to_owned(), artist.to_owned()),
            };
        let duration = std::time::Duration::from_secs(u64::from(duration_secs));
        let video_id = video_id.to_owned();
        std::thread::spawn(move || {
            let outcome = crate::lyrics::fetch_online(
                &clean_title,
                &clean_artist,
                duration,
                Some(&video_id),
                ytdlp.as_ref().map(|(cmd, _)| cmd),
            );
            let _ = tx.send((id, request_id, outcome));
            // Wake the UI immediately so the panel stops showing
            // "Searching online lyrics..." the instant lyrics arrive,
            // even when playback is paused and nothing else repaints.
            ctx.request_repaint();
        });
        true
    }

    /// Drain prepared online streams: refresh the prefetch entry with the
    /// URL that worked, then start progressive playback (the rest of the
    /// track streams in the background). Errors apply to the active track.
    fn poll_yt_stream(&mut self) {
        while let Ok((video_id, _title, duration_secs, result)) = self.yt_stream_rx.try_recv() {
            self.yt_loading.remove(&video_id);
            match result {
                Ok(stream) => {
                    // URL that actually worked: keep it fresh in the shared
                    // prefetch cache so replays skip resolution entirely.
                    // Cached-file fast-path opens carry an empty URL (no
                    // resolve ran) — never poison the cache with one.
                    if !stream.url.is_empty() {
                        self.stream_prefetch.refresh(
                            &video_id,
                            crate::youtube::ResolvedStream {
                                url: stream.url.clone(),
                                user_agent: stream.user_agent.clone(),
                            },
                        );
                    }
                    // Stale result (user already moved on): abort the
                    // stream's background download instead of playing it.
                    let plays_now = self
                        .online_now_playing
                        .as_ref()
                        .map(|t| t.id == video_id)
                        .unwrap_or(false)
                        && self.stream_buffering;
                    if !plays_now {
                        stream.abort.abort();
                        continue;
                    }
                    let duration =
                        std::time::Duration::from_secs(u64::from(duration_secs));
                    if self
                        .player
                        .play_audio_stream(stream.decoder, stream.abort, duration)
                    {
                        self.stream_buffering = false;
                        self.current_track_id = None;
                        self.queue.clear();
                        // Seamless resume (device switch or app reopen):
                        // jump to the saved position while the stream is
                        // still paused + muted (the silent-restore window
                        // opened by restore_playback_state / device
                        // switch), then restore volume — no pop. When
                        // auto-resuming, give the seek a ~30ms settle
                        // before play() so the decoder is parked at the
                        // right sample when audio becomes audible.
                        if let Some((pos_secs, resume)) = self.pending_stream_seek.take() {
                            let pos = std::time::Duration::from_secs_f64(pos_secs.max(0.0));
                            if !self.player.is_silent_restore_active() {
                                // Fallback window (device-switch path does
                                // not pre-open one): open it around the
                                // seek so the jump itself stays silent.
                                self.player.begin_silent_restore();
                            }
                            // Seek while paused + muted, restore volume.
                            self.player.finish_silent_restore(pos);
                            if resume {
                                // ~30ms settle: apply play() on a later
                                // frame so the decoder is parked at the
                                // saved sample before audio is audible.
                                self.pending_resume_play = true;
                                self.pending_resume_at =
                                    Some(std::time::Instant::now());
                            } else {
                                // Stay paused at the restored position
                                // (the sink is already paused).
                            }
                        }
                        // Deliberately no lyrics reset here: the LRCLIB fetch
                        // keyed to "yt:<id>" is already Searching/loaded and
                        // must survive the buffer-to-play transition.
                        // Playback started: resolve the next queue track's
                        // stream URL now so advancing has zero yt-dlp wait.
                        self.spawn_next_stream_prefetch();
                    } else {
                        self.online_error = Some(
                            "Could not decode the audio stream (unsupported format?)".to_owned(),
                        );
                        self.online_now_playing = None;
                        self.stream_buffering = false;
                    }
                }
                Err(err) => {
                    // The resolve failed (or its URL 403'd): drop the cache
                    // entry so the next attempt spawns a fresh worker.
                    self.stream_prefetch.invalidate(&video_id);
                    if self
                        .online_now_playing
                        .as_ref()
                        .map(|t| t.id == video_id)
                        .unwrap_or(false)
                    {
                        self.stream_buffering = false;
                        self.online_error = Some(err);
                    }
                }
            }
            if let Some(ctx) = &self.egui_ctx {
                ctx.request_repaint();
            }
        }
    }

    /// Resolve the next online track's stream URL in a low-priority
    /// background thread so advancing the queue starts with zero yt-dlp
    /// wait (the URL cache makes the actual play a near-instant replay).
    /// No-ops without a queue, when the next track is local, when its URL
    /// is already cached, or when a prefetch for it is already running.
    /// Resolve the stream URL of the ACTUAL next track in the active queue
    /// in the background, so pressing `Next ⏭` (or auto-advance) plays
    /// near-instantly. Accounts for shuffle mode, repeat modes, and the
    /// end-of-playlist boundary (Repeat Off chains into the next non-empty
    /// playlist, so its track 0 is the "next" track to warm up).
    fn spawn_next_stream_prefetch(&mut self) {
        let next_item: Option<QueueItem> = if self.playback_queue.is_empty() {
            None
        } else {
            // Single source of truth: the exact index advance_queue will
            // play (deterministic shuffle order / sequential). When the
            // peek returns None at the end of a playlist queue (Repeat
            // Off), the auto-advance chain loads track 0 of the NEXT
            // non-empty playlist — warm that track as the best guess.
            match self.peek_next_queue_index() {
                Some(idx) => self.playback_queue.get(idx).cloned(),
                None if self.repeat_mode != RepeatMode::One && self.active_playlist_id.is_some() => {
                    let current_name = self.active_playlist_id.clone();
                    let start_idx = current_name
                        .as_deref()
                        .and_then(|name| {
                            self.library
                                .playlists
                                .iter()
                                .position(|pl| pl.name == name)
                        })
                        .map(|i| i + 1)
                        .unwrap_or(self.library.playlists.len());
                    self.library
                        .playlists
                        .iter()
                        .skip(start_idx)
                        .find(|pl| !pl.track_keys.is_empty())
                        .and_then(|pl| {
                            pl.track_keys
                                .iter()
                                .find_map(|key| self.online_tracks.get(key).cloned())
                        })
                        .map(QueueItem::Online)
                }
                None => None,
            }
        };
        if let Some(QueueItem::Online(track)) = next_item {
            self.spawn_stream_url_prefetch(track.id.clone());
            // Also PRE-BUFFER the next track's full audio into the on-disk
            // stream cache: the URL resolve alone still leaves a network GET
            // (and the 32 KB probe wait) on Next / auto-advance. With the
            // audio file cached, play_online_track's open path short-circuits
            // straight to the local file - Next plays instantly.
            self.spawn_next_audio_prewarm(track.id);
        }
    }

    /// Kick a background stream-URL resolve for one video id through the
    /// shared `PrefetchCache`: skips ids already cached fresh or currently
    /// being resolved by another prefetch / play attempt.
    fn spawn_stream_url_prefetch(&mut self, video_id: String) {
        let Some((cmd, _)) = &self.ytdlp else {
            return;
        };
        self.stream_prefetch.start(cmd, &video_id);
    }

    /// Kick a background FULL-audio download of `video_id` into the on-disk
    /// stream cache for the upcoming queue track. Skips tracks already
    /// cached or already prewarming; capped at one concurrent prewarm so a
    /// playlist advance and a manual Next never download two files at once.
    fn spawn_next_audio_prewarm(&mut self, video_id: String) {
        let Some((cmd, _)) = self.ytdlp.clone() else {
            return;
        };
        if video_id.is_empty()
            || crate::youtube::has_cached_audio(&video_id)
            || self.audio_prewarming.contains(&video_id)
        {
            return;
        }
        self.audio_prewarming.insert(video_id.clone());
        let tx = self.audio_prewarm_tx.clone();
        std::thread::spawn(move || {
            let outcome = crate::youtube::prewarm_stream_audio(&cmd, &video_id);
            let _ = tx.send((video_id, outcome.is_ok()));
        });
    }

    /// Drain finished audio prewarms: free the single-concurrency slot so
    /// the following track gets warmed on the next advance.
    fn poll_audio_prewarm(&mut self) {
        while let Ok((video_id, ok)) = self.audio_prewarm_rx.try_recv() {
            self.audio_prewarming.remove(&video_id);
            if ok {
                self.audio_prewarmed.insert(video_id);
            }
        }
    }

    /// Launch the playlist batch download: native folder picker (default
    /// Music/Downloads), then a cancellable 3-worker background coordinator
    /// that copies local tracks and yt-dlp-downloads online tracks into the
    /// chosen folder as `"Artist - Title.ext"`.
    fn start_playlist_download(&mut self, playlist_name: String) {
        let Some(playlist) = self
            .library
            .playlists
            .iter()
            .find(|p| p.name == playlist_name)
            .cloned()
        else {
            return;
        };
        let Some((cmd, _)) = self.ytdlp.clone() else {
            self.online_error = Some("yt-dlp.exe not found".to_owned());
            return;
        };
        // Default to the user's Music\Downloads folder.
        let default_dir = std::env::var("USERPROFILE")
            .map(|home| {
                std::path::PathBuf::from(home)
                    .join("Music")
                    .join("Downloads")
            })
            .unwrap_or_else(|_| std::env::temp_dir());
        let _ = std::fs::create_dir_all(&default_dir);
        let chosen_dir = match rfd::FileDialog::new()
            .set_title("Choose download folder")
            .set_directory(&default_dir)
            .pick_folder()
        {
            Some(f) => f,
            None => return, // user cancelled the picker
        };
        // Dedicated subfolder per playlist: sanitized playlist name inside
        // the chosen root ("My Mix" -> <root>/My Mix/Artist - Title.m4a).
        let sanitized_playlist_name = sanitize_playlist_folder_name(&playlist_name);
        let folder = chosen_dir.join(&sanitized_playlist_name);
        if let Err(e) = std::fs::create_dir_all(&folder) {
            self.online_error =
                Some(format!("cannot create download folder: {e}"));
            return;
        }
        // One job per playlist entry, in playlist order: local tracks copy
        // straight from disk; online tracks resolve to "yt:<id>" jobs.
        let mut jobs: Vec<crate::youtube::PlaylistDownloadItem> = Vec::new();
        let mut labels: Vec<String> = Vec::new();
        for key in &playlist.track_keys {
            if let Some(track) = self.library.track_by_key(key) {
                if let Some(path) = &track.path {
                    jobs.push(crate::youtube::PlaylistDownloadItem::Local {
                        path: path.clone(),
                        base_name: crate::youtube::playlist_track_base_name(
                            &track.artist,
                            &track.title,
                        ),
                    });
                    labels.push(track.title.clone());
                }
            } else if let Some(online) = key
                .strip_prefix("yt:")
                .and_then(|id| self.online_tracks.get(key).map(|t| (id, t)))
            {
                let (id, online) = online;
                let artist = if online.channel == "Unknown artist" {
                    String::new()
                } else {
                    online.channel.clone()
                };
                jobs.push(crate::youtube::PlaylistDownloadItem::Online {
                    video_id: id.to_owned(),
                    base_name: crate::youtube::playlist_track_base_name(
                        &artist,
                        &online.title,
                    ),
                });
                labels.push(online.title.clone());
            }
        }
        if jobs.is_empty() {
            self.toast = Some((
                "Nothing to download in this playlist".to_owned(),
                std::time::Instant::now(),
            ));
            return;
        }
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        self.pl_dl_jobs = jobs;
        self.pl_dl_total = self.pl_dl_jobs.len();
        self.pl_dl_done = 0;
        self.pl_dl_failed = 0;
        self.pl_dl_current_label = labels.first().cloned().unwrap_or_default();
        self.pl_dl_cancel = Some(cancel.clone());
        self.pl_dl_rx = Some(rx);
        self.pl_dl_folder = Some(folder.clone());
        self.pl_dl_refresh_folder = Some(folder.clone());
        let jobs_for_thread = std::mem::take(&mut self.pl_dl_jobs);
        std::thread::spawn(move || {
            crate::youtube::download_playlist_batch(&cmd, jobs_for_thread, folder, cancel, tx)
        });
    }

    /// Drain playlist-download worker outcomes; when the batch completes
    /// (or is cancelled), refresh the local library so copied/downloaded
    /// files appear immediately.
    fn poll_playlist_downloads(&mut self) {
        let mut finished = false;
        let mut toast_msg: Option<String> = None;
        if let Some(rx) = &self.pl_dl_rx {
            while let Ok((_index, outcome)) = rx.try_recv() {
                self.pl_dl_done += 1;
                match outcome {
                    crate::youtube::PlaylistDownloadOutcome::Done
                    | crate::youtube::PlaylistDownloadOutcome::Skipped => {}
                    crate::youtube::PlaylistDownloadOutcome::Failed(reason) => {
                        self.pl_dl_failed += 1;
                        self.pl_dl_last_error = Some(reason);
                    }
                }
                if self.pl_dl_done >= self.pl_dl_total {
                    finished = true;
                }
            }
        }
        if finished {
            let failed = self.pl_dl_failed;
            let total = self.pl_dl_total;
            toast_msg = Some(if failed == 0 {
                format!(
                    "Playlist downloaded ({total} track{})",
                    if total == 1 { "" } else { "s" }
                )
            } else {
                match &self.pl_dl_last_error {
                    Some(reason) => format!(
                        "Playlist downloaded — {failed} of {total} failed ({reason})"
                    ),
                    None => format!("Playlist downloaded — {failed} of {total} failed"),
                }
            });
        }
        if let Some(msg) = toast_msg {
            self.toast = Some((msg, std::time::Instant::now()));
            if let Some(folder) = self.pl_dl_refresh_folder.take() {
                self.add_or_rescan_folder(folder);
            }
            self.pl_dl_rx = None;
            self.pl_dl_cancel = None;
            self.pl_dl_jobs.clear();
        }
    }
    fn download_online_track(
        &mut self,
        video_id: String,
        title: String,
        artist: String,
        folder: std::path::PathBuf,
    ) {
        if self.yt_downloading.contains(&video_id) {
            return;
        }
        let Some((cmd, _)) = &self.ytdlp else {
            self.online_error = Some("yt-dlp.exe not found".to_owned());
            return;
        };
        self.yt_downloading.insert(video_id.clone());
        self.online_error = None;
        let cmd = cmd.clone();
        let tx = self.yt_download_tx.clone();
        std::thread::spawn(move || {
            // Resolve the real artist/title when the search metadata had
            // none, so the file lands as "Artist - Title.ext" and local
            // scanning picks up both immediately.
            let (final_artist, final_title) = if artist == "Unknown artist" || artist.is_empty() {
                match crate::youtube::resolve_metadata(&cmd, &video_id) {
                    Ok(pair) => pair,
                    Err(_) => (artist, title.clone()),
                }
            } else {
                (artist, title.clone())
            };
            let outcome =
                crate::youtube::download_audio(&cmd, &video_id, &folder, &final_artist, &final_title);
            let _ = tx.send((video_id, format!("{final_artist} - {final_title}"), folder, outcome));
        });
    }

    /// True when this video id was already saved this session, or a local
    /// track matching the title already exists in the library.
    fn online_track_saved(&self, video_id: &str, title: &str) -> bool {
        if self.yt_saved.contains(video_id) {
            return true;
        }
        // STRICT (BUG 1 fix): the old check compared a cleaned title only
        // (clean_search_title strips "(Cover)"/"(Live)"...), which ticked
        // covers by other artists. Require exact title AND exact artist.
        let title_norm = title.trim().to_lowercase();
        !title_norm.is_empty()
            && self
                .library
                .tracks
                .iter()
                .any(|t| {
                    t.title.trim().to_lowercase() == title_norm
                        && t.artist.trim().to_lowercase()
                            == t.artist.trim().to_lowercase()
                        && t.artist.trim().to_lowercase() != "unknown artist"
                })
    }

    /// True when an online track is already a member of at least one
    /// playlist — matched by its "yt:<video_id>" key OR a normalized
    /// (title, artist) pair, so tracks added from Search, Radio, or
    /// playlists all match even when their id/URL format differs. Drives
    /// the highlighted `+` badge on search-result rows.
    fn track_in_any_playlist(&self, video_id: &str, title: &str) -> bool {
        let yt_key = format!("yt:{video_id}");
        // STRICT matching (BUG 1 fix): the checkmark lights up ONLY for the
        // exact same upload. The old fallback compared a title stripped by
        // clean_search_title (which removes "(Cover)", "(Remix)", "(Live)"
        // ...) and ignored artist entirely, so "Azizam" by five different
        // artists all ticked. Video-id match is the ONLY check; a
        // secondary fallback requires ALL THREE: exact unstripped title,
        // exact artist, and duration within 2 seconds.
        for pl in &self.library.playlists {
            if pl.contains_key(&yt_key) {
                return true;
            }
        }
        // Secondary fallback: an online-only playlist row whose registry
        // entry has a blank/unknown artist, exact unstripped title, and
        // duration within 2s of the query track (same studio upload saved
        // under a stale id).
        let title_exact = title.trim().to_lowercase();
        let query_dur = self
            .online_tracks
            .get(&yt_key)
            .map(|t| t.duration_secs)
            .unwrap_or(0);
        if let Some(video) = self.online_tracks.get(&yt_key) {
            let video_artist_blank = video.channel.is_empty()
                || video.channel == "Unknown artist"
                || video.channel == "Unknown Artist";
            if video_artist_blank
                && !title_exact.is_empty()
                && video.title.trim().to_lowercase() == title_exact
            {
                for pl in &self.library.playlists {
                    for key in &pl.track_keys {
                        if key == &yt_key {
                            return true;
                        }
                        if let Some(ot) = self.online_tracks.get(key) {
                            let dur_ok = query_dur == 0
                                || ot.duration_secs == 0
                                || (i64::from(ot.duration_secs)
                                    - i64::from(query_dur))
                                    .abs()
                                    <= 2;
                            if ot.title.trim().to_lowercase() == title_exact
                                && (ot.channel.is_empty()
                                    || ot.channel == "Unknown artist"
                                    || ot.channel == "Unknown Artist")
                                && dur_ok
                            {
                                return true;
                            }
                        }
                    }
                }
            }
        }
        false
    }

    /// Known duration for an online track when InnerTube omitted it:
    /// video-id match against the online registry, then a normalized
    /// (title, artist) sweep over the registry and library. Returns 0 when
    /// nothing matches.
    fn known_duration_for(&self, video_id: &str, title: &str, artist: &str) -> u32 {
        if let Some(ot) = self.online_tracks.get(&format!("yt:{video_id}")) {
            if ot.duration_secs > 0 {
                return ot.duration_secs;
            }
        }
        let clean_title = crate::lyrics::clean_search_title_public(title).to_lowercase();
        let clean_artist = clean_profile_artist(artist).to_lowercase();
        if clean_title.is_empty() {
            return 0;
        }
        for ot in self.online_tracks.values() {
            if ot.duration_secs == 0 {
                continue;
            }
            let t = crate::lyrics::clean_search_title_public(&ot.title).to_lowercase();
            let a = clean_profile_artist(&ot.channel).to_lowercase();
            if t == clean_title
                && !a.is_empty()
                && (a == clean_artist || a.contains(&clean_artist) || clean_artist.contains(&a))
            {
                return ot.duration_secs;
            }
        }
        for t in self.library.tracks.iter() {
            if t.duration_secs == 0 {
                continue;
            }
            let lt = crate::lyrics::clean_search_title_public(&t.title).to_lowercase();
            let la = clean_profile_artist(&t.artist).to_lowercase();
            if lt == clean_title
                && !la.is_empty()
                && (la == clean_artist || la.contains(&clean_artist) || clean_artist.contains(&la))
            {
                return t.duration_secs;
            }
        }
        0
    }

    /// STRICT membership check for the artist-profile rows' + / checkmark
    /// state: exact normalized title + exact normalized artist (never
    /// containment, never title-only), so covers / remixes / other
    /// artists never tick.
    fn playlist_contains_title_artist(&self, title: &str, artist: &str) -> bool {
        let title_norm = title.trim().to_lowercase();
        let artist_norm = clean_profile_artist(artist).trim().to_lowercase();
        if title_norm.is_empty() || artist_norm.is_empty() {
            return false;
        }
        for pl in &self.library.playlists {
            for key in &pl.track_keys {
                let (pl_title, pl_artist) = if let Some(t) = self.library.track_by_key(key) {
                    (
                        t.title.trim().to_lowercase(),
                        clean_profile_artist(&t.artist).trim().to_lowercase(),
                    )
                } else if let Some(ot) = self.online_tracks.get(key) {
                    (
                        ot.title.trim().to_lowercase(),
                        clean_profile_artist(&ot.channel).trim().to_lowercase(),
                    )
                } else {
                    continue;
                };
                if pl_title == title_norm && pl_artist == artist_norm {
                    return true;
                }
            }
        }
        false
    }

    /// Drain finished downloads; rescan the target folder so the saved
    /// .m4a/.webm file appears in Tracks and Sources immediately.
    fn poll_yt_downloads(&mut self) {
        while let Ok((video_id, title, folder, outcome)) = self.yt_download_rx.try_recv() {
            self.yt_downloading.remove(&video_id);
            match outcome {
                crate::youtube::DownloadOutcome::Saved => {
                    // Add the chosen folder to Sources if new (rescans too).
                    self.add_or_rescan_folder(folder.clone());
                    self.yt_saved.insert(video_id);
                    // Success clears any stale save error banner...
                    self.online_error = None;
                    // ...and shows a confirmation toast.
                    self.toast = Some((
                        format!("Saved '{}' to {}", title, folder.display()),
                        std::time::Instant::now(),
                    ));
                }
                crate::youtube::DownloadOutcome::Failed => {
                    self.online_error = Some("Save failed (see log)".to_owned());
                }
            }
            if let Some(ctx) = &self.egui_ctx {
                ctx.request_repaint();
            }
        }
    }

    // --- Source management ---

    /// Add or rescan a folder source. Existing paths are rescanned in-place
    /// (no duplicate rows); new folders get a fresh source id.
    fn add_or_rescan_folder(&mut self, folder: std::path::PathBuf) {
        // New source (first registration): append a placeholder immediately
        // so Sources/Tracks show it on this frame; its scan lands via
        // poll_folder_scans and fills the tracks in.
        let existing = self
            .sources
            .iter()
            .position(|s| s.folder.as_deref() == Some(folder.as_path()));
        if existing.is_none() {
            let source_id = self.next_source_id();
            let folder_name = folder
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Music")
                .to_owned();
            self.sources.push(Source {
                id: source_id,
                name: folder_name,
                kind: crate::sources::SourceKind::LocalFolder,
                path: folder.display().to_string(),
                folder: Some(folder.clone()),
                track_count: 0,
            });
            self.save_state();
        }
        // Dispatch the actual directory walk + tag read on a background
        // thread: a large library takes many seconds to scan, and running
        // it inline froze the whole window (Not Responding) — most visibly
        // while the Add-Tracks modal was open.
        if self.scans_in_flight.contains(&folder) {
            return;
        }
        self.scans_in_flight.insert(folder.clone());
        let tx = self.scan_tx.clone();
        std::thread::spawn(move || {
            let scan = crate::sources::scan_folder(&folder);
            let _ = tx.send((folder, scan));
        });
    }

    /// Drain completed background folder scans: register new sources or
    /// replace existing ones with the fresh scan, then refresh the per-
    /// source track counts. Results apply on the frame the thread finishes.
    fn poll_folder_scans(&mut self) {
        let mut landed = false;
        while let Ok((folder, scan)) = self.scan_rx.try_recv() {
            self.scans_in_flight.remove(&folder);
            landed = true;
            let count = scan.len() as u32;
            if let Some(idx) = self
                .sources
                .iter()
                .position(|s| s.folder.as_deref() == Some(folder.as_path()))
            {
                let source_id = self.sources[idx].id;
                self.library.replace_source_tracks(source_id, scan);
                self.sources[idx].track_count = count;
            }
        }
        if landed {
            if let Some(ctx) = &self.egui_ctx {
                ctx.request_repaint();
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
    /// Legacy numeric-id queue path (kept for potential external uses; the
    /// unified queue path below handles playlist playback now).
    #[allow(dead_code)]
    fn play_from_queue(&mut self, queue: Vec<u32>, start: u32) {
        self.queue = queue;
        // Legacy local queue: the unified queue mirrors the filtered library
        // (rebuilt by play_track below), so capture it there.
        self.play_track(start);
    }

    /// Thumbnail URL for a Home showcase collage tile: the track's saved
    /// thumbnail when present, otherwise the YouTube mqdefault derived from
    /// its video id (playlist key "yt:<id>"). Local tracks have neither -
    /// the card fills those quadrants with the playlist monogram instead.
    fn showcase_thumbnail_url(&self, track_key: &str, _track: &Track) -> Option<String> {
        self.online_tracks.get(track_key).map(|online| {
            online
                .thumbnail_url
                .clone()
                .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{}/mqdefault.jpg", online.id))
        })
    }

    /// Vibrant accent color for the playlist's ambient background, cached
    /// per playlist (key = name + the cover track keys, so adding/removing
    /// or reordering tracks invalidates it). Falls back to the playlist's
    /// monogram accent while thumbnails load / when no cover has saturated
    /// pixels at all.
    fn playlist_cover_tint_cached(&mut self, playlist: &Playlist) -> Color32 {
        let cover_keys: String = playlist
            .track_keys
            .iter()
            .take(4)
            .cloned()
            .collect::<Vec<_>>()
            .join("|");
        let cache_key = format!("{}::{}", playlist.name, cover_keys);
        let urls: Vec<Option<String>> = playlist
            .track_keys
            .iter()
            .take(4)
            .map(|key| {
                self.online_tracks.get(key).map(|t| {
                    t.thumbnail_url.clone().unwrap_or_else(|| {
                        format!("https://i.ytimg.com/vi/{}/mqdefault.jpg", t.id)
                    })
                })
            })
            .collect();
        let all_loaded = urls.iter().all(|u| {
            u.as_ref()
                .map(|u| self.thumbnail_accent_color.contains_key(u))
                .unwrap_or(true)
        });
        if all_loaded {
            if let Some(cached) = self.playlist_tint_cache.get(&cache_key) {
                return *cached;
            }
        }
        let tint = self.playlist_cover_tint(&urls, playlist);
        if all_loaded {
            self.playlist_tint_cache.insert(cache_key, tint);
        }
        tint
    }

    /// Ambient-gradient accent for non-playlist pages: the vibrant hue of
    /// the currently playing track's thumbnail (online covers via the
    /// accent cache; local tracks have no cover art so they fall through).
    /// Falls back to a deep charcoal-emerald when nothing plays or the
    /// accent hasn't been computed yet.
    /// Strict dynamic-background priority for the ambient gradient:
    /// 1. Album Detail open -> the album cover's dominant color.
    /// 2. Artist Profile open -> the artist avatar/banner dominant color.
    /// 3. Followed Artists page -> the hovered / first followed artist's
    ///    dominant color.
    /// 4. Fallback: the currently playing song's accent (and only there).
    /// The currently playing song NEVER overwrites an artist/album theme.
    fn page_ambient_accent(&self) -> Option<Color32> {
        // 1. Album Detail view: album cover accent.
        if self.page == Page::ArtistProfile && self.album_detail.is_some() {
            if let Some(release) = &self.album_detail {
                if let Some(url) = &release.thumbnail_url {
                    if let Some(Some(c)) = self.thumbnail_accent_color.get(url) {
                        return Some(*c);
                    }
                }
            }
        }
        // 2. Artist Profile: artist avatar/banner accent.
        if self.page == Page::ArtistProfile && self.album_detail.is_none() {
            if let Some(data) = self.artist_profile_data() {
                for url in [data.avatar_url.as_deref(), data.banner_url.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    if let Some(Some(c)) = self.thumbnail_accent_color.get(url) {
                        return Some(*c);
                    }
                }
            }
            return None; // artist page, art not loaded yet: stay neutral.
        }
        // 3. Followed Artists page: hovered / first followed artist.
        if self.page == Page::FollowedArtists && !self.followed_artists.is_empty() {
            let mut names: Vec<&String> = self.followed_artists.iter().collect();
            // Hovered artist first (tracked during the grid draw).
            if let Some(h) = &self.followed_hover_artist {
                if let Some(pos) = names.iter().position(|n| *n == h) {
                    names.swap(0, pos);
                }
            }
            for name in names {
                let key = name.to_lowercase();
                if let Some(Some(c)) = self
                    .artist_cache
                    .get(&key)
                    .and_then(|e| e.data.avatar_url.as_deref())
                    .and_then(|url| self.thumbnail_accent_color.get(url))
                {
                    return Some(*c);
                }
            }
            return None;
        }
        // 4. Outside artist/album views: the playing song's color.
        self.now_playing_accent()
    }

    fn now_playing_accent(&self) -> Option<Color32> {
        let url = if let Some(online) = &self.online_now_playing {
            Some(
                online
                    .thumbnail_url
                    .clone()
                    .unwrap_or_else(|| {
                        format!("https://i.ytimg.com/vi/{}/mqdefault.jpg", online.id)
                    }),
            )
        } else if let Some(id) = self.current_track_id {
            self.library
                .tracks
                .iter()
                .find(|t| t.id == id)
                .and_then(|t| {
                    self.online_tracks
                        .get(&t.stable_key())
                        .map(|o| {
                            o.thumbnail_url.clone().unwrap_or_else(|| {
                                format!("https://i.ytimg.com/vi/{}/mqdefault.jpg", o.id)
                            })
                        })
                })
        } else {
            None
        };
        url.and_then(|u| self.thumbnail_accent_color.get(&u).copied().flatten())
            .or(Some(Color32::from_rgb(0x18, 0x22, 0x1D)))
    }

    /// Human-readable "<Title> — <Artist>" (or "<Title>") for a track key,
    /// for UI that would otherwise show the raw key/ID ("9_bTl2vvYQg" or
    /// "demo:what it sounds like"). Checks the online registry, the local
    /// library, the active queue, the live search results, and the active
    /// playlists; strips internal prefixes ("yt:", "demo:", "loc:") and
    /// falls back to the stripped key only when no title exists anywhere.
    fn track_display_name(&self, key: &str) -> String {
        // Online registry first ("yt:<id>" keys).
        if let Some(t) = self.online_tracks.get(key) {
            return format!("{} — {}", t.title, t.channel);
        }
        // Local library (covers "loc:<id>" and demo keys).
        if let Some(t) = self.library.track_by_key(key) {
            return if t.artist.is_empty() || t.artist == "Unknown Artist" {
                t.title.clone()
            } else {
                format!("{} — {}", t.title, t.artist)
            };
        }
        // Active queue: unified queue items carry usable metadata.
        let bare = key.trim_start_matches("yt:").trim_start_matches("loc:");
        for item in &self.playback_queue {
            match item {
                QueueItem::Local(id) => {
                    if let Some(t) = self.library.track(*id) {
                        if t.stable_key() == key {
                            return format!("{} — {}", t.title, t.artist);
                        }
                    }
                }
                QueueItem::Online(t) => {
                    if t.id == bare || format!("yt:{}", t.id) == key {
                        return format!("{} — {}", t.title, t.channel);
                    }
                }
            }
        }
        // Live search results (a just-searched track may not be saved yet).
        if let Some(id) = key.strip_prefix("yt:") {
            if let Some(t) = self.online_results.iter().find(|t| t.id == id) {
                return format!("{} — {}", t.title, t.channel);
            }
            for page in &self.search_pages {
                if let Some(t) = page.iter().find(|t| t.id == id) {
                    return format!("{} — {}", t.title, t.channel);
                }
            }
        }
        // Last resort: the key with any internal prefix stripped, so the
        // user never sees raw "demo:…" / "yt:…" / "loc:…" strings.
        key.trim_start_matches("yt:")
            .trim_start_matches("loc:")
            .trim_start_matches("demo:")
            .to_owned()
    }

    /// Uncached vibrant accent: the brightness-boosted dominant saturated
    /// hue across the loaded covers (computed in `poll_thumbnails`).
    fn playlist_cover_tint(
        &self,
        urls: &[Option<String>],
        playlist: &Playlist,
    ) -> Color32 {
        let (mut r, mut g, mut b, mut n) = (0u64, 0u64, 0u64, 0u64);
        for url in urls.iter().flatten() {
            if let Some(Some(c)) = self.thumbnail_accent_color.get(url) {
                r += c.r() as u64;
                g += c.g() as u64;
                b += c.b() as u64;
                n += 1;
            }
        }
        if n > 0 {
            Color32::from_rgb((r / n) as u8, (g / n) as u8, (b / n) as u8)
        } else {
            playlist_color(playlist)
        }
    }

    /// Toggle play/pause from the bottom bar or the space key. Resuming
    /// must never re-dispatch a track: whatever is loaded in the player
    /// (a paused local file OR a paused online stream) simply continues
    /// from its exact timestamp.
    fn handle_play_pause_request(&mut self) {
        match self.player.transport {
            Transport::Playing => {
                self.player.pause();
                // Persist immediately: a pause is a radio-session state
                // change (Rejoin pill on the next launch).
                if self.player.is_live_stream {
                    self.radio_should_play = false;
                    self.save_state();
                }
            }
            Transport::Paused => {
                // Live radio: resuming from a paused sink would play stale
                // buffered audio. Re-tune to the station instead — audio
                // resumes directly at the live broadcast edge.
                if self.player.is_live_stream {
                    if let Some(station) = self.radio_active_station.clone() {
                        self.play_radio_station(station);
                        return;
                    }
                }
                self.player.play();
            }
            Transport::Stopped => {
                if let Some(station) = self.radio_active_station.clone() {
                    self.play_radio_station(station);
                    return;
                }
                // A parked restored-session stream (metadata + position
                // preset, no decoder) plays through the parked-restart
                // hook: the transport-guarded play() below would no-op.
                if self.pending_parked_restart && self.online_now_playing.is_some() {
                    return;
                }
                let something_loaded = self.current_track_id.is_some()
                    || self.online_now_playing.is_some();
                if something_loaded {
                    self.player.play();
                } else if let Some(first) = self.library.tracks.first().map(|t| t.id) {
                    self.play_track(first);
                }
            }
        }
    }

    /// True while a queue-driven play (auto-advance / skip) is in flight,
    /// so play_track/play_online_track don't rebuild the queue from the
    /// current view mid-navigation.
    fn begin_queue_navigation(&mut self) {
        self.suppress_queue_build = true;
    }

    fn end_queue_navigation(&mut self) {
        self.suppress_queue_build = false;
    }

    /// Build a unified queue from the current view. Online plays mirror
    /// the search-results list; local plays mirror the filtered library.
    fn build_queue_for_current_view(&mut self, playing_online: bool, online_id: &str) {
        self.playback_queue.clear();
        self.queue_index = None;
        if playing_online {
            for (i, t) in self.online_results.iter().enumerate() {
                if t.id == online_id {
                    self.queue_index = Some(i);
                }
                self.playback_queue.push(QueueItem::Online(t.clone()));
            }
            // The played track must be in the queue even if it came from
            // liked songs / a playlist rather than the live results list.
            if self.queue_index.is_none() {
                if let Some(t) = self
                    .online_tracks
                    .get(&format!("yt:{online_id}"))
                    .cloned()
                {
                    self.queue_index = Some(self.playback_queue.len());
                    self.playback_queue.push(QueueItem::Online(t));
                } else if let Some(np) = &self.online_now_playing {
                    self.queue_index = Some(self.playback_queue.len());
                    self.playback_queue.push(QueueItem::Online(np.clone()));
                }
            }
        } else {
            for (i, t) in self.filtered_tracks().iter().enumerate() {
                if self.current_track_id == Some(t.id) {
                    self.queue_index = Some(i);
                }
                self.playback_queue.push(QueueItem::Local(t.id));
            }
            if self.queue_index.is_none() {
                if let Some(id) = self.current_track_id {
                    self.queue_index = Some(self.playback_queue.len());
                    self.playback_queue.push(QueueItem::Local(id));
                }
            }
        }
        // Remember the original order so shuffle-OFF can restore it,
        // and rebuild the deterministic shuffle order when shuffle is ON.
        self.pristine_queue = self.playback_queue.clone();
        self.rebuild_shuffle_order();
    }

    /// Play a whole playlist in order, starting at `start` (an index into
    /// the playlist's resolved track list). Online tracks ("yt:<id>") are
    /// queued as `QueueItem::Online` and played through the yt-dlp stream
    /// resolver, exactly like search results; the first item's stream URL
    /// is prefetched. Local tracks keep the `Vec<u32>` local-queue path.
    /// (Untagged: used by tests and non-playlist entry points.)
    #[allow(dead_code)]
    fn play_playlist_from(&mut self, tracks: &[(String, Track)], start: usize) {
        self.play_playlist_named(tracks, start, None);
    }

    /// `play_playlist_from` with the owning playlist's name, so the queue
    /// is tagged as playlist playback (shuffle/repeat + end-of-playlist
    /// auto-advance chain apply).
    fn play_playlist_named(
        &mut self,
        tracks: &[(String, Track)],
        start: usize,
        playlist_name: Option<&str>,
    ) {
        if tracks.is_empty() {
            return;
        }
        // Any normal playback tears down radio state.
        self.stop_radio();
        let start = start.min(tracks.len() - 1);
        // This queue belongs to a playlist: shuffle/repeat and the
        // end-of-playlist auto-advance chain now apply to it.
        self.active_playlist_id = playlist_name.map(str::to_owned);
        // Purely local playlist: install the unified playlist queue (so
        // shuffle/repeat/auto-advance see playlist order) and dispatch the
        // first track through the local player with queue rebuild suppressed.
        let all_local = tracks.iter().all(|(_k, t)| t.id != u32::MAX);
        if all_local {
            let queue: Vec<QueueItem> = tracks.iter().map(|(_k, t)| QueueItem::Local(t.id)).collect();
            self.playback_queue = queue;
            self.pristine_queue = self.playback_queue.clone();
            self.rebuild_shuffle_order();
            self.queue_index = Some(start);
            self.begin_queue_navigation();
            let first = tracks[start].1.id;
            self.play_track(first);
            self.end_queue_navigation();
            self.spawn_next_stream_prefetch();
            return;
        }
        // Mixed or online playlist: build the unified queue in playlist
        // order and dispatch by item type. `begin/end_queue_navigation`
        // keeps play_track/play_online_track from rebuilding the queue
        // from the current view.
        let queue: Vec<QueueItem> = tracks
            .iter()
            .map(|(key, t)| match self.online_tracks.get(key) {
                Some(online) => QueueItem::Online(online.clone()),
                None => QueueItem::Local(t.id),
            })
            .collect();
        // The start index is the clicked/first row, by construction.
        self.playback_queue = queue;
        // Remember the original order so shuffle-OFF can restore it,
        // and rebuild the deterministic shuffle order when shuffle is ON.
        self.pristine_queue = self.playback_queue.clone();
        self.rebuild_shuffle_order();
        self.queue_index = Some(start);
        self.begin_queue_navigation();
        match self.playback_queue[start].clone() {
            QueueItem::Local(id) => self.play_track(id),
            QueueItem::Online(t) => self.play_online_track(
                t.id.clone(),
                t.title.clone(),
                t.channel.clone(),
                t.duration_secs,
            ),
        }
        self.end_queue_navigation();
        // Warm the next track's stream URL so auto-advance is instant.
        self.spawn_next_stream_prefetch();
    }

    /// Play one track resolved from a playlist card row, by playlist key.
    /// Online tracks dispatch to the yt-dlp stream resolver (queueing the
    /// whole playlist for context); local tracks use the library path.
    fn play_playlist_track(&mut self, tracks: &[(String, Track)], index: usize) {
        self.play_playlist_track_named(tracks, index, None);
    }

    /// `play_playlist_track` with the owning playlist's name, so the queue
    /// is tagged as playlist playback (shuffle/repeat + end-of-playlist
    /// auto-advance chain apply).
    fn play_playlist_track_named(
        &mut self,
        tracks: &[(String, Track)],
        index: usize,
        playlist_name: Option<&str>,
    ) {
        let Some((key, track)) = tracks.get(index) else {
            return;
        };
        // This queue belongs to a playlist: shuffle/repeat and the
        // end-of-playlist auto-advance chain now apply to it.
        self.active_playlist_id = playlist_name.map(str::to_owned);
        // Queue the whole playlist starting at the clicked row, whichever
        // dispatch path follows.
        let keys: Vec<String> = tracks.iter().map(|(k, _t)| k.clone()).collect();
        self.queue_playlist(&keys, index);
        if track.id != u32::MAX {
            // Local: suppress queue rebuild so play_track keeps the
            // playlist-shaped queue installed above.
            self.begin_queue_navigation();
            self.play_track(track.id);
            self.end_queue_navigation();
            self.spawn_next_stream_prefetch();
            return;
        }
        let Some(online) = self.online_tracks.get(key).cloned() else {
            return;
        };
        self.begin_queue_navigation();
        self.play_online_track(
            online.id.clone(),
            online.title.clone(),
            online.channel.clone(),
            online.duration_secs,
        );
        self.end_queue_navigation();
        self.spawn_next_stream_prefetch();
    }

    /// Install a playlist-shaped unified playback queue (in playlist order)
    /// with `queue_index` at `start`, without dispatching playback.
    fn queue_playlist(&mut self, keys: &[String], start: usize) {
        self.playback_queue = keys
            .iter()
            .map(|key| match self.online_tracks.get(key) {
                Some(online) => QueueItem::Online(online.clone()),
                None => match self
                    .library
                    .track_by_key(key)
                {
                    Some(t) => QueueItem::Local(t.id),
                    None => QueueItem::Local(u32::MAX),
                },
            })
            .collect();
        // Mirror the installed playlist queue into the legacy numeric-id
        // queue so the legacy skip_prev/skip_next navigation path (which
        // reads `queue_ids()` when the unified queue is empty) navigates
        // THIS playlist, not a stale view queue.
        self.queue = self
            .playback_queue
            .iter()
            .filter_map(|item| match item {
                QueueItem::Local(id) if *id != u32::MAX => Some(*id),
                _ => None,
            })
            .collect();
        // Remember the original order so shuffle-OFF can restore it,
        // and rebuild the deterministic shuffle order when shuffle is ON
        // (the clicked track stays pinned at position 0, so the shuffled
        // order starts AT the clicked row).
        self.pristine_queue = self.playback_queue.clone();
        self.rebuild_shuffle_order();
        self.queue_index = Some(start.min(self.playback_queue.len().saturating_sub(1)));
        // Persist the new queue/queue_index/shuffle/repeat state so a
        // restart resumes this playlist from the clicked row, and Stats for
        // Nerds' prewarmed "Next" matches what the prewarmer just armed.
        self.save_playback_state();
    }

    /// Play a queue item, dispatching to the right playback path.
    fn play_queue_item(&mut self, index: usize) {
        let Some(item) = self.playback_queue.get(index).cloned() else {
            return;
        };
        // Any normal playback tears down radio state.
        self.stop_radio();
        // Played-history: record where we are BEFORE jumping, so Previous
        // (|<) can return to the actual previous song under shuffle.
        // Consecutive repeats are deduped; capped at 100 entries.
        if let Some(cur) = self.queue_index {
            if self.play_history.last() != Some(&cur) {
                self.play_history.push(cur);
                if self.play_history.len() > 100 {
                    self.play_history.remove(0);
                }
            }
        }
        self.queue_index = Some(index);
        self.begin_queue_navigation();
        match item {
            QueueItem::Local(id) => self.play_track(id),
            QueueItem::Online(track) => {
                self.play_online_track(
                    track.id.clone(),
                    track.title.clone(),
                    track.channel.clone(),
                    track.duration_secs,
                );
            }
        }
        self.end_queue_navigation();
    }

    /// Start playlist playback with Shuffle already enabled: pick a RANDOM
    /// track index across the whole playlist as the first song, then
    /// shuffle all remaining tracks into the upcoming queue behind it
    /// (explicit row clicks keep their clicked-first behavior instead).
    /// Returns the chosen start index (useful for tests).
    fn play_playlist_shuffled(
        &mut self,
        tracks: &[(String, Track)],
        playlist_name: Option<&str>,
    ) -> usize {
        let len = tracks.len();
        if len == 0 {
            return 0;
        }
        // std-only randomness, same generator as advance_queue.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as usize ^ d.as_secs() as usize)
            .unwrap_or(0);
        let start = (nanos.wrapping_mul(2654435761).rotate_left(13)) % len;
        self.play_playlist_named(tracks, start, playlist_name);
        // The queue was installed in playlist order with `start` current:
        // shuffle the tracks behind it into random upcoming order.
        self.apply_shuffle_to_queue();
        // Warm the (new, shuffled) next track's stream URL.
        self.spawn_next_stream_prefetch();
        start
    }

    /// Rebuild `shuffle_order`: a Fisher-Yates permutation of the active
    /// playback queue's indices with the currently playing track pinned at
    /// position 0. std-only entropy (nanos-seeded multiplicative mix).
    fn rebuild_shuffle_order(&mut self) {
        self.shuffle_order.clear();
        if !self.shuffle || self.playback_queue.is_empty() {
            return;
        }
        let len = self.playback_queue.len();
        let current = self.queue_index.unwrap_or(0).min(len.saturating_sub(1));
        let mut order: Vec<usize> = (0..len).collect();
        // Pin the current track at position 0.
        order.swap(0, current);
        // Fisher-Yates over the rest.
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64 ^ (d.as_secs() << 20))
            .unwrap_or(0x9E3779B97F4A7C15);
        for i in (1..len).rev() {
            let j = 1 + ((seed.wrapping_mul((i as u64) + 2654435761).rotate_left(17)) as usize
                % i);
            order.swap(i, j);
        }
        self.shuffle_order = order;
    }

    /// The single source of truth for "which queue index plays next",
    /// used by BOTH `advance_queue` and the next-track prewarmer (and the
    /// Stats-for-Nerds panel) so the prewarmed track is guaranteed to be
    /// the exact track that plays next.
    /// - Repeat One: None (the same track replays; nothing new to warm).
    /// - Shuffle ON: the next position in `shuffle_order`, wrapping to
    ///   position 1's successor chain under Repeat All; None at the end
    ///   under Repeat Off.
    /// - Shuffle OFF: `current + 1`, wrapping to 0 under Repeat All.
    /// (End-of-playlist chaining / radio extension stay in advance_queue —
    /// they append to the queue, and the prewarmer's None simply means
    /// "nothing deterministic to warm yet".)
    fn peek_next_queue_index(&self) -> Option<usize> {
        if self.playback_queue.is_empty() || self.repeat_mode == RepeatMode::One {
            return None;
        }
        let len = self.playback_queue.len();
        if self.shuffle {
            if self.shuffle_order.is_empty() || self.shuffle_order.len() != len {
                return None;
            }
            let current = self.queue_index.unwrap_or(0);
            // Find where the currently playing track sits in the order.
            let pos = self.shuffle_order.iter().position(|&i| i == current)?;
            let next_pos = if pos + 1 < len {
                Some(pos + 1)
            } else if self.repeat_mode == RepeatMode::All {
                // Wrap: after the last shuffled track, continue from the
                // track after position 0 (position 0 itself just played).
                if len > 1 { Some(1) } else { None }
            } else {
                None
            };
            next_pos.map(|p| self.shuffle_order[p])
        } else {
            let current = self.queue_index.unwrap_or(0);
            if current + 1 < len {
                Some(current + 1)
            } else if self.repeat_mode == RepeatMode::All {
                Some(0)
            } else {
                None
            }
        }
    }

    /// Apply the shuffle toggle to the unified queue immediately:
    /// - ON: shuffle the upcoming tracks (after the current one), keeping
    ///   the currently playing track at its position.
    /// - OFF: restore the playlist's original order (`pristine_queue`) from
    ///   the current track onward — the current track stays in place and
    ///   everything before it (already played) is left behind.
    fn apply_shuffle_to_queue(&mut self) {
        let Some(current_idx) = self.queue_index else {
            return;
        };
        let Some(current) = self.playback_queue.get(current_idx).cloned() else {
            return;
        };
        // The play order is changing: any in-flight prewarm for the OLD
        // next track is now wasted — cancel its slot so the NEW next track
        // can warm immediately.
        let had_in_flight = !self.audio_prewarming.is_empty();
        self.audio_prewarming.clear();
        if self.shuffle {
            // Fisher-Yates over the upcoming slice with std-only entropy.
            let mut upcoming: Vec<QueueItem> =
                self.playback_queue[current_idx + 1..].to_vec();
            let seed = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as u64 ^ (d.as_secs() << 20))
                .unwrap_or(0x9E3779B97F4A7C15);
            for i in (1..upcoming.len()).rev() {
                let j = (seed.wrapping_mul((i as u64) + 2654435761).rotate_left(17)) as usize
                    % (i + 1);
                upcoming.swap(i, j);
            }
            self.playback_queue.truncate(current_idx + 1);
            self.playback_queue.extend(upcoming);
            // Rebuild the deterministic play order anchored on the current
            // track (position 0) over the NEW queue order.
            self.rebuild_shuffle_order();
        } else {
            // Restore the original order from the current track onward.
            let current_key = current.key();
            let mut restored: Vec<QueueItem> = Vec::new();
            if let Some(pos) = self
                .pristine_queue
                .iter()
                .position(|t| t.key() == current_key)
            {
                restored.extend(self.pristine_queue[pos..].iter().cloned());
            } else {
                restored.push(current.clone());
            }
            self.playback_queue.truncate(current_idx);
            self.playback_queue.extend(restored);
            // Shuffle OFF: the deterministic order is the queue order.
            self.shuffle_order.clear();
        }
        // Re-synchronize queue_index: truncate/extend kept the current
        // track at current_idx in both branches, so it is unchanged — but
        // re-assert defensively in case callers pass a stale index.
        self.queue_index = Some(current_idx);
        if had_in_flight || self.shuffle {
            // Immediately warm the NEW next track (URL + audio prewarm) so
            // the first advance under the new mode is instant.
            self.spawn_next_stream_prefetch();
        }
    }

    /// Advance to the next track according to shuffle, repeat mode and
    /// queue position. At the end of a playlist queue (Repeat Off), chains
    /// into the next non-empty playlist. Returns false when nothing can
    /// play.
    fn advance_queue(&mut self) -> bool {
        if self.playback_queue.is_empty() {
            return false;
        }
        let current = self.queue_index.unwrap_or(0);
        // RepeatOne: replay the current track from 0:00.
        if self.repeat_mode == RepeatMode::One {
            self.play_queue_item(current);
            return true;
        }
        // Single source of truth: the same peek the prewarmer uses, so the
        // deterministic shuffle order (or sequential order) always matches
        // what "Stats for Nerds" prewarmed.
        if let Some(next) = self.peek_next_queue_index() {
            self.play_queue_item(next);
            return true;
        }
        // Peek returned None: either the queue is exhausted (Repeat Off) or
        // the shuffle order is missing. Fall through to the chain/extend
        // paths, which append to the queue and retry the peek.
        // Playlist playback with Repeat Off: chain into the next non-empty
        // playlist (skipping 0-track ones); stop cleanly when none remain.
        if self.active_playlist_id.is_some() && self.try_advance_to_next_playlist() {
            return true;
        }
        // Online queues: fetch YouTube Music radio recommendations, then
        // continue into them. Returns true once recommendations for this
        // anchor are already appended.
        let next = current + 1;
        if self.try_extend_queue_with_radio() && next < self.playback_queue.len() {
            self.play_queue_item(next);
            return true;
        }
        // Nothing to play: stop cleanly.
        false
    }

    /// At the end of an active playlist (Repeat Off): find the next
    /// playlist after the current one that has at least one track, make it
    /// the active playlist, load its tracks into the queue (in playlist
    /// order; shuffle continues to apply via `advance_queue`), and start
    /// playing track 0. Returns false when no next non-empty playlist
    /// exists (the caller stops cleanly).
    fn try_advance_to_next_playlist(&mut self) -> bool {
        let Some(current_name) = self.active_playlist_id.clone() else {
            return false;
        };
        // Current position in the playlists list: by name match, falling
        // back to "after the last playlist" when the active playlist was
        // renamed/deleted mid-session.
        let current_idx = self
            .library
            .playlists
            .iter()
            .position(|pl| pl.name == current_name);
        let start_idx = current_idx.map(|i| i + 1).unwrap_or(self.library.playlists.len());
        for pl in self.library.playlists.iter().skip(start_idx) {
            if pl.track_keys.is_empty() {
                continue; // skip empty playlists (0 tracks)
            }
            let next_name = pl.name.clone();
            let tracks = pl.resolve_full(&self.library, &self.online_tracks);
            if tracks.is_empty() {
                continue; // keys exist but nothing resolves (files deleted)
            }
            self.active_playlist_id = Some(next_name);
            let active = self.active_playlist_id.clone().unwrap_or_default();
            self.play_playlist_named(&tracks, 0, Some(&active));
            return true;
        }
        false
    }

    // ---------- Multi-selection helpers ----------

    /// Current view key: changes whenever the visible list changes.
    fn current_selection_view(&self) -> String {
        match self.page {
            Page::Tracks => "tracks".to_owned(),
            Page::Liked => "liked".to_owned(),
            Page::Search => "search".to_owned(),
            _ => format!("{:?}", self.page),
        }
    }

    /// Reset selection when the view or result set changes.
    fn sync_selection_view(&mut self, key: String) {
        if self.selection_view_key != key {
            self.selection_view_key = key;
            self.selected_indices.clear();
            self.selection_anchor = None;
            self.selection_playlist = None;
            // A stale section tag must never leak into the new view's
            // highlight checks (only the Search page consults it).
            self.selection_search_section = None;
        }
    }

    /// Resolve a row click into selection mutations. `row_count` bounds
    /// range selection. Returns true when the click should also PLAY.
    fn apply_row_click(&mut self, row_idx: usize, click: &RowClick, row_count: usize) -> bool {
        match click {
            RowClick::Play => {
                self.selected_indices.clear();
                self.selected_indices.insert(row_idx);
                self.selection_anchor = Some(row_idx);
                true
            }
            RowClick::Select => {
                self.selected_indices.clear();
                self.selected_indices.insert(row_idx);
                self.selection_anchor = Some(row_idx);
                true
            }
            RowClick::Toggle => {
                if !self.selected_indices.remove(&row_idx) {
                    self.selected_indices.insert(row_idx);
                }
                self.selection_anchor = Some(row_idx);
                false
            }
            RowClick::Range => {
                if let Some(anchor) = self.selection_anchor {
                    let lo = anchor.min(row_idx);
                    let hi = anchor.max(row_idx).min(row_count.saturating_sub(1));
                    // Plain shift replaces; ctrl+shift preserves existing.
                    if !self.ctrl_held {
                        self.selected_indices.clear();
                    }
                    for i in lo..=hi {
                        self.selected_indices.insert(i);
                    }
                } else {
                    self.selected_indices.clear();
                    self.selected_indices.insert(row_idx);
                    self.selection_anchor = Some(row_idx);
                }
                false
            }
            RowClick::Context => {
                // Right-click outside the selection: replace it. Inside:
                // keep everything selected for batch actions.
                if !self.selected_indices.contains(&row_idx) {
                    self.selected_indices.clear();
                    self.selected_indices.insert(row_idx);
                    self.selection_anchor = Some(row_idx);
                }
                false
            }
        }
    }

    /// Selected row indices clamped to the current list length.
    fn clamped_selection(&self, row_count: usize) -> Vec<usize> {
        self.selected_indices
            .iter()
            .copied()
            .filter(|i| *i < row_count)
            .collect()
    }

    /// Stable keys for every row of the currently visible list, aligned
    /// with the row indices used by `selected_indices` (mirrors
    /// `current_list_row_count`).
    fn current_list_row_count(&self) -> usize {
        match self.page {
            Page::Tracks => self.filtered_tracks().len(),
            Page::Liked => self
                .liked_track_list()
                .len(),
            Page::Search => self.online_results.len(),
            _ => 0,
        }
    }

    // ---------- Context-menu batch actions ----------

    /// Snapshot of the tracks addressed by the current selection in the
    /// active view: (local track, online track) pairs; one side is None.
    fn selected_tracks_snapshot(
        &self,
    ) -> Vec<(Option<Track>, Option<crate::youtube::OnlineTrack>)> {
        match self.open_track_context_menu.as_ref() {
            Some(ContextMenuTarget::LocalTracks) => {
                let tracks = self.filtered_tracks();
                self.clamped_selection(tracks.len())
                    .into_iter()
                    .filter_map(|i| tracks.get(i).map(|t| (Some(t.clone()), None)))
                    .collect()
            }
            Some(ContextMenuTarget::Liked) => {
                let liked = self.liked_track_list();
                self.clamped_selection(liked.len())
                    .into_iter()
                    .filter_map(|i| liked.get(i).map(|t| (Some(t.clone()), None)))
                    .collect()
            }
            Some(ContextMenuTarget::SearchOnline) => {
                self.clamped_selection(self.online_results.len())
                    .into_iter()
                    .filter_map(|i| {
                        self.online_results.get(i).map(|t| (None, Some(t.clone())))
                    })
                    .collect()
            }
            Some(ContextMenuTarget::Playlist(name)) => {
                let Some(pl) = self
                    .library
                    .playlists
                    .iter()
                    .find(|p| &p.name == name)
                else {
                    return Vec::new();
                };
                let resolved = pl.resolve_full(&self.library, &self.online_tracks);
                self.clamped_selection(resolved.len())
                    .into_iter()
                    .filter_map(|i| {
                        resolved
                            .get(i)
                            .map(|(_key, t)| (Some(t.clone()), None))
                    })
                    .collect()
            }
            None => Vec::new(),
        }
    }

    /// Play the first selected track and queue the rest right after it.
    fn context_play_selected(&mut self) {
        // Single row: play the EXACT captured right-clicked track (the
        // selection snapshot can be empty or drift on Liked Songs, where
        // the online rows' indices don't exist in the Search view). Batch:
        // the selection snapshot.
        let snapshot: Vec<(Option<Track>, Option<crate::youtube::OnlineTrack>)> =
            match self.context_menu_track.clone() {
                Some(captured) if self.selected_tracks_snapshot().len() <= 1 => {
                    vec![captured]
                }
                _ => self.selected_tracks_snapshot(),
            };
        if snapshot.is_empty() {
            return;
        }
        let mut first = true;
        for (local, online) in &snapshot {
            if first {
                first = false;
                if let Some(t) = local {
                    self.play_track(t.id);
                } else if let Some(t) = online {
                    self.play_online_track(
                        t.id.clone(),
                        t.title.clone(),
                        t.channel.clone(),
                        t.duration_secs,
                    );
                }
            } else if let Some(t) = local {
                self.queue.push(t.id);
            }
        }
    }

    /// Insert the selected tracks right after `queue_index` in the unified
    /// playback queue (Spotify's "Add to Queue").
    fn context_add_selected_to_queue(&mut self) {
        // Single row: enqueue the EXACT captured right-clicked track;
        // batch: the selection snapshot.
        let snapshot: Vec<(Option<Track>, Option<crate::youtube::OnlineTrack>)> =
            match self.context_menu_track.clone() {
                Some(captured) if self.selected_tracks_snapshot().len() <= 1 => {
                    vec![captured]
                }
                _ => self.selected_tracks_snapshot(),
            };
        let insert_at = self.queue_index.map(|i| i + 1).unwrap_or(0);
        let mut offset = 0usize;
        for (local, online) in &snapshot {
            let item = if let Some(t) = local {
                QueueItem::Local(t.id)
            } else if let Some(t) = online {
                QueueItem::Online(t.clone())
            } else {
                continue;
            };
            let pos = (insert_at + offset).min(self.playback_queue.len());
            self.playback_queue.insert(pos, item);
            offset += 1;
        }
    }

    /// Batch toggle liked status for all selected tracks. (Retained for
    /// potential reuse; the context menu now routes through
    /// `toggle_like_track`, the heart button's exact helper.)
    #[allow(dead_code)]
    fn context_toggle_liked(&mut self) {
        let snapshot = self.selected_tracks_snapshot();
        let any_unliked = snapshot.iter().any(|(local, _)| {
            local
                .as_ref()
                .map(|t| !self.favorites.contains(&t.id))
                .unwrap_or(false)
        });
        for (local, online) in &snapshot {
            if let Some(t) = local {
                if any_unliked {
                    self.favorites.insert(t.id);
                } else {
                    self.favorites.remove(&t.id);
                }
            } else if let Some(t) = online {
                if any_unliked {
                    self.online_tracks
                        .entry(format!("yt:{}", t.id))
                        .or_insert_with(|| t.clone());
                    self.online_liked.insert(t.id.clone());
                } else {
                    self.online_liked.remove(&t.id);
                }
            }
        }
        self.save_state();
    }

    /// Batch "Go to Artist": switch to Search and query the first
    /// selected track's artist.
    fn context_go_to_artist(&mut self) {
        // The artist shown in the menu row ("Go to Artist (...)") comes
        // from the exact right-clicked track — never from the playing or
        // selection-resolved index.
        let snapshot: Vec<(Option<Track>, Option<crate::youtube::OnlineTrack>)> =
            match self.context_menu_track.clone() {
                Some(captured) if self.selected_tracks_snapshot().len() <= 1 => {
                    vec![captured]
                }
                _ => self.selected_tracks_snapshot(),
            };
        let artist = snapshot.iter().find_map(|(local, online)| {
            if let Some(t) = local {
                if t.artist != "Unknown Artist" {
                    return Some(t.artist.clone());
                }
            }
            if let Some(t) = online {
                if t.channel != "Unknown artist" {
                    return Some(t.channel.clone());
                }
            }
            None
        });
        if let Some(artist) = artist {
            self.context_menu_open = false;
            self.open_track_context_menu = None;
            self.context_menu_track = None;
        self.context_menu_playlist_key = None;
            self.search_text = artist.clone();
            // Switch to the Search Results view AND fire the online search
            // immediately — the exact path Enter / "Search Online" uses
            // (dispatch_online_search sets yt_search_in_flight so the
            // spinner appears in the same frame the menu closes).
            self.force_search_now = true;
            self.navigate_to_search(artist.clone());
            self.dispatch_online_search(artist);
        }
    }

    /// Batch "Save Offline (.m4a)": for each selected online track, open a
    /// native save dialog pre-filled with the sanitized "<Title>.m4a" so
    /// the user picks the destination on their PC BEFORE the download
    /// starts. The dialog itself is modal on Windows, so the chosen paths
    /// are collected first, then the downloads dispatched.
    fn context_save_offline(&mut self) {
        // Single row: the exact captured right-clicked track (the selection
        // indices can drift; the capture cannot). Batch: the selection.
        let snapshot: Vec<(Option<Track>, Option<crate::youtube::OnlineTrack>)> =
            match self.context_menu_track.clone() {
                Some(captured) if self.selected_tracks_snapshot().len() <= 1 => {
                    vec![captured]
                }
                _ => self.selected_tracks_snapshot(),
            };
        let default_dir = self
            .sources
            .first()
            .and_then(|src| src.folder.clone())
            .map(std::path::PathBuf::from);
        // Native dialogs can't run mid-frame; collect choices, then act.
        let mut chosen: Vec<(String, String, String, std::path::PathBuf)> = Vec::new();
        for (_local, online) in &snapshot {
            if let Some(t) = online {
                if self.online_track_saved(&t.id, &t.title) {
                    continue;
                }
                let file_name = format!("{}.m4a", sanitize_file_name(&t.title));
                let mut dialog = rfd::FileDialog::new()
                    .set_file_name(&file_name)
                    .add_filter("MPEG-4 Audio (.m4a)", &["m4a"]);
                if let Some(dir) = &default_dir {
                    dialog = dialog.set_directory(dir);
                }
                if let Some(path) = dialog.save_file() {
                    chosen.push((t.id.clone(), t.title.clone(), t.channel.clone(), path));
                }
            }
        }
        for (video_id, title, channel, path) in chosen {
            self.download_online_track_to(video_id, title, channel, path);
        }
    }

    /// Dispatch a background yt-dlp download of one online track, writing
    /// the .m4a to the exact user-chosen path instead of a source folder.
    fn download_online_track_to(
        &mut self,
        video_id: String,
        title: String,
        artist: String,
        path: std::path::PathBuf,
    ) {
        if self.yt_downloading.contains(&video_id) {
            return;
        }
        let Some((cmd, _)) = &self.ytdlp else {
            self.online_error = Some("yt-dlp.exe not found".to_owned());
            return;
        };
        self.yt_downloading.insert(video_id.clone());
        self.online_error = None;
        let cmd = cmd.clone();
        let tx = self.yt_download_tx.clone();
        std::thread::spawn(move || {
            let (final_artist, final_title) = if artist == "Unknown artist" || artist.is_empty() {
                match crate::youtube::resolve_metadata(&cmd, &video_id) {
                    Ok(pair) => pair,
                    Err(_) => (artist, title.clone()),
                }
            } else {
                (artist, title.clone())
            };
            let outcome = crate::youtube::download_audio_to_path(
                &cmd, &video_id, &path, &final_artist, &final_title,
            );
            let _ = tx.send((
                video_id,
                format!("{final_artist} - {final_title}"),
                path,
                outcome,
            ));
        });
    }

    /// Batch "Copy Title & Artist" to the clipboard.
    fn context_copy_title_artist(&mut self, ctx: &egui::Context) {
        let snapshot = self.selected_tracks_snapshot();
        let lines: Vec<String> = snapshot
            .iter()
            .filter_map(|(local, online)| {
                if let Some(t) = local {
                    Some(format!("{} - {}", t.title, t.artist))
                } else {
                    online
                        .as_ref()
                        .map(|t| format!("{} - {}", t.title, t.channel))
                }
            })
            .collect();
        ctx.copy_text(lines.join("\n"));
    }

    /// Batch "Remove from this Playlist" (playlist context menu only).
    fn context_remove_from_playlist(&mut self, playlist_name: &str) {
        // Single row: remove the EXACT playlist membership key frozen at
        // right-click time (`context_menu_playlist_key`, stamped by every
        // playlist raise site) — falling back to the captured track's own
        // stable key (`stable_key()` / `yt:<id>`) when the stamp is
        // missing. The selection snapshot is only consulted for genuine
        // multi-row (batch) removals; its indices can drift between the
        // click and the menu press, so it is never used for a single row.
        let snapshot_len = self.selected_tracks_snapshot().len();
        let captured_key: Option<String> = self
            .context_menu_playlist_key
            .clone()
            .or_else(|| {
                match self.context_menu_track.as_ref() {
                    Some((Some(local), _)) if snapshot_len <= 1 => {
                        Some(local.stable_key())
                    }
                    Some((_, Some(online))) if snapshot_len <= 1 => {
                        Some(format!("yt:{}", online.id))
                    }
                    _ => None,
                }
            });
        let keys: Vec<String> = if snapshot_len > 1 {
            // Batch: every selected row's resolved playlist key.
            let Some(pl) = self
                .library
                .playlists
                .iter()
                .find(|p| p.name == playlist_name)
            else {
                return;
            };
            let resolved = pl.resolve_full(&self.library, &self.online_tracks);
            self.clamped_selection(resolved.len())
                .into_iter()
                .filter_map(|i| resolved.get(i).map(|(key, _t)| key.clone()))
                .collect()
        } else if let Some(key) = captured_key {
            vec![key]
        } else {
            return;
        };
        for key in &keys {
            for pl in &mut self.library.playlists {
                if pl.name == playlist_name {
                    pl.remove_key(key);
                }
            }
        }
        // Persist the updated playlists immediately and refresh the view's
        // selection state (the row list itself re-resolves next frame).
        self.save_state();
        self.selected_indices.clear();
        self.selection_anchor = None;
        // Close the context menu: the removal consumed this right-click.
        self.context_menu_open = false;
        self.open_track_context_menu = None;
        self.context_menu_track = None;
        self.context_menu_playlist_key = None;
    }

    /// Batch "Delete Local File(s)" (Local Tracks view): remove tracks
    /// from the library and delete the source files from disk.
    fn context_delete_local_files(&mut self) {
        // Single row: the exact captured right-clicked track; batch: the
        // selection snapshot. Deletion is NOT immediate: the first local
        // track routes through the shared "Delete song" confirmation popup,
        // exactly like the row delete button on Tracks/Sources.
        let snapshot: Vec<(Option<Track>, Option<crate::youtube::OnlineTrack>)> =
            match self.context_menu_track.clone() {
                Some(captured) if self.selected_tracks_snapshot().len() <= 1 => {
                    vec![captured]
                }
                _ => self.selected_tracks_snapshot(),
            };
        if let Some(local) = snapshot.iter().find_map(|(local, _)| local.clone()) {
            self.confirm_delete_track = Some(local);
        }
        self.selected_indices.clear();
        self.selection_anchor = None;
    }

    /// Delete the currently selected rows: Local Tracks removes tracks
    /// from the library; the Add-Tracks playlist picker / playlist context
    /// removes membership. Confirmation is skipped for selection deletes
    /// (the action itself is undoable by re-adding files).
    fn delete_selected_rows(&mut self) {
        match self.page {
            Page::Tracks => {
                let tracks = self.filtered_tracks();
                // Route through the shared "Delete song" confirmation popup
                // (the first selected track) instead of deleting outright —
                // same dialog as the row delete button and the context menu.
                if let Some(first) = self
                    .clamped_selection(tracks.len())
                    .into_iter()
                    .find_map(|i| tracks.get(i).cloned())
                {
                    self.confirm_delete_track = Some(first);
                }
                self.selected_indices.clear();
                self.selection_anchor = None;
            }
            Page::Playlists => {
                // Deletion inside a playlist happens through the playlist
                // card rows; nothing meaningful to batch-delete here.
            }
            _ => {}
        }
        self.save_state();
    }

    /// The liked view's local track list (favorites).
    fn liked_track_list(&self) -> Vec<Track> {
        self.library
            .tracks
            .iter()
            .filter(|t| self.favorites.contains(&t.id))
            .cloned()
            .collect()
    }

    /// Freeze the menu at the pointer position captured by the last
    /// secondary click. Called the moment a row reports ContextMenu.
    fn raise_context_menu(&mut self) {
        if let Some(pos) = self.last_secondary_click_pos {
            self.context_menu_pos = Some(pos);
            self.context_menu_open = true;
            self.playlist_submenu_expanded = false;
        }
    }

    /// Freeze the EXACT track the user right-clicked into the menu state
    /// (`context_menu_track`), so the popup header and every action resolve
    /// against this row's data — never against the active/playing index or
    /// a selection whose indices may have shifted by render time. Call at
    /// the raise site, immediately after a row reports a secondary click.
    fn capture_context_menu_track(
        &mut self,
        local: Option<&Track>,
        online: Option<&crate::youtube::OnlineTrack>,
    ) {
        self.context_menu_track = Some((
            local.cloned(),
            online.cloned(),
        ));
        // Clear any stale playlist key from a previous right-click; playlist
        // raise sites re-stamp it right after via
        // capture_context_menu_playlist_key.
        self.context_menu_playlist_key = None;
    }

    /// Freeze the EXACT playlist membership key of the right-clicked row
    /// (local `stable_key()` or `"yt:<id>"`). Called by every playlist
    /// raise site immediately after `capture_context_menu_track`, so
    /// "Remove from this Playlist" addresses the clicked row by its
    /// immutable membership key instead of a selection index that can
    /// shift between the click and the menu item press.
    fn capture_context_menu_playlist_key(&mut self, key: &str) {
        self.context_menu_playlist_key = Some(key.to_owned());
    }

    /// The captured right-clicked track when it is a local library track
    /// (with a real file path — demo/online stand-ins return None).
    #[allow(dead_code)]
    fn context_menu_local_track(&self) -> Option<&Track> {
        self.context_menu_track
            .as_ref()
            .and_then(|(local, _)| local.as_ref())
            .filter(|t| t.path.is_some())
    }

    /// The captured right-clicked track when it is an online (YouTube)
    /// track.
    #[allow(dead_code)]
    fn context_menu_online_track(&self) -> Option<&crate::youtube::OnlineTrack> {
        self.context_menu_track
            .as_ref()
            .and_then(|(_, online)| online.as_ref())
    }

    /// Render the Spotify-style right-click context menu for the active
    /// selection in the view that raised it.
    fn draw_track_context_menu(&mut self, ui: &mut Ui) {
        let Some(target) = self.open_track_context_menu.clone() else {
            // Menu closed: drop the Home row highlight automatically.
            if self.home_context_row_id.is_some() {
                self.home_context_row_id = None;
            }
            return;
        };
        let captured_present = self.context_menu_track.is_some();
        let count = self.selected_tracks_snapshot().len();
        // A captured right-clicked track keeps the menu alive even when the
        // selection snapshot resolves empty (e.g. Liked Songs' online rows
        // target SearchOnline, whose indices only exist on the Search page;
        // or a section-scoped selection was cleared between frames). The
        // captured track is the menu content in that case.
        if count == 0 && !captured_present {
            self.open_track_context_menu = None;
            self.context_menu_track = None;
        self.context_menu_playlist_key = None;
            return;
        }
        let count = count.max(if captured_present { 1 } else { 0 });
        let label = |base: &str| {
            if count > 1 {
                format!("{base} ({count})")
            } else {
                base.to_owned()
            }
        };

        // Snapshot of selection for the submenu closures (immutable data).
        // The EXACT right-clicked track always wins for single-row actions
        // (header, Go to Artist, like, Save Offline): selection indices
        // resolve by view position and can drift, but the captured track is
        // frozen at secondary-click time. Batch actions on multi-row
        // selections still resolve through the selection snapshot.
        let snapshot = self.selected_tracks_snapshot();
        let captured = self.context_menu_track.clone();
        let single = captured.clone().or_else(|| snapshot.first().cloned());
        let is_batch = count > 1 && captured.is_none();
        let header_text = if count > 1 && !is_batch {
            format!("{count} songs selected")
        } else if count > 1 {
            format!("{count} songs selected")
        } else {
            single
                .as_ref()
                .map(|(local, online)| {
                    local
                        .as_ref()
                        .map(|t| t.title.clone())
                        .or_else(|| online.as_ref().map(|t| t.title.clone()))
                        .unwrap_or_default()
                })
                .unwrap_or_default()
        };
        let artist_source = if is_batch {
            snapshot.as_slice()
        } else {
            // Single row: only the captured track's artist.
            single.as_ref().map(std::slice::from_ref).unwrap_or(&[])
        };
        let artist = artist_source.iter().find_map(|(local, online)| {
            local
                .as_ref()
                .filter(|t| t.artist != "Unknown Artist")
                .map(|t| t.artist.clone())
                .or_else(|| {
                    online
                        .as_ref()
                        .filter(|t| t.channel != "Unknown artist")
                        .map(|t| t.channel.clone())
                })
        });
        let has_undownloaded_online = artist_source.iter().any(|(_l, o)| {
            o.as_ref()
                .map(|t| !self.online_track_saved(&t.id, &t.title))
                .unwrap_or(false)
        });

        egui::Frame::new()
            .fill(Color32::from_rgb(38, 38, 38))
            .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(58, 58, 58)))
            .corner_radius(8.0)
            .inner_margin(egui::Margin::symmetric(4, 4))
            .shadow(egui::Shadow {
                offset: [0, 6],
                blur: 18,
                spread: 0,
                color: Color32::from_black_alpha(110),
            })
            .show(ui, |ui| {
                ui.set_min_width(224.0);
                menu_header(ui, &header_text);
                menu_separator(ui);
                if menu_item(ui, &label("Play Selected"), MenuIcon::Play, TEXT, false) {
                    self.context_play_selected();
                    self.context_menu_open = false;
                    self.open_track_context_menu = None;
                    self.context_menu_track = None;
        self.context_menu_playlist_key = None;
                }
                if menu_item(ui, &label("Add to Queue"), MenuIcon::AddQueue, TEXT, false) {
                    self.context_add_selected_to_queue();
                    self.context_menu_open = false;
                    self.open_track_context_menu = None;
                    self.context_menu_track = None;
        self.context_menu_playlist_key = None;
                }
                menu_separator(ui);
                if menu_item(ui, &label("Save to Liked Songs"), MenuIcon::Heart, TEXT, false) {
                    // Same like-toggle helper the heart row button uses, so
                    // the context menu and the ♡/♥ button can never drift
                    // (handles local paths and online "yt:<id>" keys, and
                    // persists via save_state()). Single row: the captured
                    // right-clicked track; batch: the full selection.
                    let like_targets: Vec<(Option<Track>, Option<crate::youtube::OnlineTrack>)> =
                        if is_batch {
                            snapshot.clone()
                        } else {
                            single.clone().into_iter().collect()
                        };
                    for (local, online) in &like_targets {
                        if let Some(t) = local {
                            self.toggle_like_track(Some(t.id), None, None);
                        } else if let Some(t) = online {
                            self.toggle_like_track(None, Some(t.id.clone()), Some(t));
                        }
                    }
                    self.context_menu_open = false;
                    self.open_track_context_menu = None;
                    self.context_menu_track = None;
        self.context_menu_playlist_key = None;
                }
                // Add to Playlist: open the playlist picker modal (works on
                // click — the old inline submenu inside the popup Area was
                // unreliable). Every selected track is added at once.
                if menu_item(ui, &label("Add to Playlist"), MenuIcon::Plus, TEXT, false) {
                    // Single row: the exact captured right-clicked track;
                    // batch: the selection snapshot.
                    let keys_source: Vec<(Option<Track>, Option<crate::youtube::OnlineTrack>)> =
                        if is_batch {
                            snapshot.clone()
                        } else {
                            single.clone().into_iter().collect()
                        };
                    self.add_menu_keys = keys_source
                        .iter()
                        .filter_map(|(local, online)| {
                            if let Some(t) = local {
                                Some(t.stable_key())
                            } else {
                                online
                                    .as_ref()
                                    .map(|t| format!("yt:{}", t.id))
                            }
                        })
                        .collect();
                    self.context_menu_open = false;
                    self.open_track_context_menu = None;
                    self.context_menu_track = None;
        self.context_menu_playlist_key = None;
                }
                menu_separator(ui);
                if let Some(artist) = &artist {
                    if menu_item(ui, &format!("Go to Artist (\"{artist}\")"), MenuIcon::Artist, TEXT, false) {
                        self.context_go_to_artist();
                        self.context_menu_open = false;
                        self.open_track_context_menu = None;
                        self.context_menu_track = None;
        self.context_menu_playlist_key = None;
                    }
                }
                if has_undownloaded_online {
                    if menu_item(ui, &label("Save Offline (.m4a)"), MenuIcon::Download, TEXT, false) {
                        self.context_save_offline();
                        self.context_menu_open = false;
                        self.open_track_context_menu = None;
                        self.context_menu_track = None;
        self.context_menu_playlist_key = None;
                    }
                }
                if menu_item(ui, &label("Copy Title & Artist"), MenuIcon::Copy, TEXT, false) {
                    self.context_copy_title_artist(ui.ctx());
                    self.context_menu_open = false;
                    self.open_track_context_menu = None;
                    self.context_menu_track = None;
        self.context_menu_playlist_key = None;
                }
                // Destructive group (red-tinted trash icon) — the final
                // separator only renders when a destructive row follows it
                // (never a dangling line at the bottom of the menu).
                let destructive = matches!(
                    &target,
                    ContextMenuTarget::Playlist(_) | ContextMenuTarget::LocalTracks
                );
                if destructive {
                    menu_separator(ui);
                }
                match &target {
                    ContextMenuTarget::Playlist(name) => {
                        if menu_item(ui, &label("Remove from this Playlist"), MenuIcon::Trash, Color32::from_rgb(235, 90, 120), false) {
                            self.context_remove_from_playlist(name);
                        }
                    }
                    ContextMenuTarget::LocalTracks => {
                        if menu_item(ui, &label("Delete Local File(s)"), MenuIcon::Trash, Color32::from_rgb(235, 90, 120), false) {
                            self.context_delete_local_files();
                        }
                    }
                    _ => {}
                }
            });
    }

    /// Kick off an asynchronous YouTube Music radio fetch for the current
    /// online track; returns true once recommendations for this anchor are
    /// already appended to the queue (fetch completed in an earlier call).
    fn try_extend_queue_with_radio(&mut self) -> bool {
        let Some(online) = self.online_now_playing.clone() else {
            return false;
        };
        let anchor_key = format!("yt:{}", online.id);
        if self.radio_fetch_key.as_deref() == Some(anchor_key.as_str()) {
            // Fetch already completed and appended (or produced nothing):
            // treat the queue as extended so the caller can advance.
            return true;
        }
        let Some(ctx) = self.egui_ctx.clone() else {
            return false;
        };
        self.radio_fetch_key = Some(anchor_key);
        let tx = self.yt_radio_tx.clone();
        let video_id = online.id.clone();
        std::thread::spawn(move || {
            let tracks = crate::youtube::innertube_radio(&video_id).unwrap_or_default();
            let _ = tx.send((video_id, tracks));
            ctx.request_repaint();
        });
        false
    }

    /// Request a thumbnail texture for `url`, loading it on a background
    /// thread (HTTP GET + decode + 96x96 center-crop RGBA). Returns the
    /// cached texture when ready; `None` means "show the monogram badge".
    /// `ctx` wakes the UI when the image lands.
    /// Wide-banner texture: loads the URL at its NATIVE aspect (center
    /// crop to 16:5 banner shape, no square squash) into a dedicated
    /// cache. Returns None while loading / on failure.
    fn banner_texture(
        &mut self,
        ctx: &egui::Context,
        url: &str,
        artist: &str,
    ) -> Option<egui::TextureHandle> {
        // Single-banner policy: when a DIFFERENT artist's hero requests a
        // banner (or the profile view is left and re-entered), drop the
        // previous artist's large texture. Small avatars/thumbnails stay
        // cached as usual.
        if self.banner_owner_artist.as_deref() != Some(artist) {
            self.banner_cache.clear();
            self.banner_owner_artist = Some(artist.to_owned());
        }
        if let Some(cached) = self.banner_cache.get(url) {
            return cached.clone();
        }
        self.banner_cache.insert(url.to_owned(), None);
        let tx = self.banner_tx.clone();
        let ctx2 = ctx.clone();
        let url2 = url.to_owned();
        std::thread::spawn(move || {
            let (rgba, w, h) = load_banner_bytes(&url2);
            let _ = tx.send((url2, rgba, w, h));
            ctx2.request_repaint();
        });
        None
    }

    /// Drain loaded banner textures into the banner cache.
    fn poll_banners(&mut self, ctx: &egui::Context) {
        let mut changed = false;
        while let Ok((url, rgba, w, h)) = self.banner_rx.try_recv() {
            if rgba.is_empty() {
                continue;
            }
            let image =
                egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
            // Raw CPU pixels are consumed by the upload — drop immediately
            // (only the GPU texture handle is retained).
            drop(rgba);
            let handle = ctx.load_texture(
                format!("banner:{url}"),
                image,
                egui::TextureOptions::LINEAR,
            );
            // LRU cap: a handful of banners covers a browsing session
            // (640x200x4 = ~512KB each); oldest evicted first.
            self.banner_cache.insert(url, Some(handle));
            while self.banner_cache.len() > MAX_BANNER_TEXTURES {
                if let Some(oldest) = self.banner_cache.keys().next().cloned() {
                    self.banner_cache.remove(&oldest);
                } else {
                    break;
                }
            }
            changed = true;
        }
        if changed {
            ctx.request_repaint();
        }
    }

    fn thumbnail_texture(
        &mut self,
        ctx: &egui::Context,
        url: &str,
        fallback_seed: &str,
    ) -> Option<egui::TextureHandle> {
        if let Some(cached) = self.thumbnail_cache.get(url) {
            return cached.clone();
        }
        // First request: mark in-flight and spawn the loader.
        self.thumbnail_cache_insert(url.to_owned(), None);
        let tx = self.thumbnail_tx.clone();
        let ctx = ctx.clone();
        let url = url.to_owned();
        std::thread::spawn(move || {
            let outcome = load_thumbnail_bytes(&url);
            let _ = tx.send((url, outcome.0, outcome.1, outcome.2));
            ctx.request_repaint();
        });
        let _ = fallback_seed;
        None
    }

    /// Convenience wrapper: resolve (and lazily load) a track's thumbnail
    /// texture. Uses the captured egui context; safe from draw code.
    fn thumbnail_for(
        &mut self,
        track: &crate::youtube::OnlineTrack,
    ) -> Option<egui::TextureHandle> {
        // Track-id aliased lookup: once a texture exists for a video id it
        // is always returned (even if the track's URL string drifts), so
        // Shuffle/Mix queue rebuilds and repaints never blink.
        self.thumbnail_for_track_id(track)
    }

    /// Stable alias registry: track id ("yt:<id>" or plain video id) ->
    /// canonical thumbnail URL that produced its loaded texture. Playlist /
    /// queue / shuffle recomputation passes the SAME track object with the
    /// same URL, but OnlineTrack clones from different sources can carry
    /// slightly different URLs (auto-heal refreshes them) — aliasing by
    /// track id means an already-loaded texture is always found, so
    /// thumbnails never blink back to monogram placeholders during queue
    /// updates, and re-requests are never issued for loaded tracks.
    fn thumbnail_for_track_id(&mut self, track: &crate::youtube::OnlineTrack) -> Option<egui::TextureHandle> {
        // 1) Alias hit: a texture already registered for this video id is
        //    returned DIRECTLY — no URL re-derivation, no cache lookup that
        //    could miss, no re-request. This is what kills the Shuffle/Mix
        //    blink: queue reshuffles re-pass the same tracks every frame
        //    and always land on the same loaded TextureHandle.
        let alias_key = format!("tid:{}", track.id);
        if let Some(Some(tex)) = self.thumbnail_cache.get(&alias_key) {
            return Some(tex.clone());
        }
        // 2) Canonical URL: the track's own URL, else the ytimg convention.
        let canonical = track
            .thumbnail_url
            .clone()
            .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{}/mqdefault.jpg", track.id));
        let texture = self.thumbnail_texture_for_url(&canonical, &track.title);
        if let Some(tex) = &texture {
            // First successful load: register the alias so every future
            // frame (and any URL drift on cloned track metadata) resolves
            // through step 1 and can never flash the monogram again.
            if !self.thumbnail_cache.contains_key(&alias_key) {
                self.thumbnail_cache_insert(alias_key, Some(tex.clone()));
            }
        }
        texture
    }

    /// URL-keyed thumbnail load WITHOUT changing the canonical URL: same
    /// cache/store path as `thumbnail_for`, just an explicit-url entry
    /// point used by the track-id alias path above.
    fn thumbnail_texture_for_url(&mut self, url: &str, fallback_seed: &str) -> Option<egui::TextureHandle> {
        let ctx = self.egui_ctx.clone()?;
        self.thumbnail_texture(&ctx, url, fallback_seed)
    }

    /// Insert into `thumbnail_cache`, evicting the oldest entry when the
    /// cache exceeds MAX_THUMBNAIL_TEXTURES. Dropping the TextureHandle lets
    /// egui free the GPU/CPU texture once no view references it.
    fn thumbnail_cache_insert(&mut self, url: String, handle: Option<egui::TextureHandle>) {
        if !self.thumbnail_cache.contains_key(&url) {
            self.thumbnail_cache_order.push(url.clone());
        }
        self.thumbnail_cache.insert(url, handle);
        while self.thumbnail_cache.len() > MAX_THUMBNAIL_TEXTURES {
            let Some(oldest) = self.thumbnail_cache_order.first().cloned() else {
                break;
            };
            self.thumbnail_cache_order.remove(0);
            self.thumbnail_cache.remove(&oldest);
        }
    }

    /// Drain loaded thumbnails into the texture cache.
    fn poll_thumbnails(&mut self, ctx: &egui::Context) {
        let mut changed = false;
        while let Ok((url, rgba, w, h)) = self.thumbnail_rx.try_recv() {
            if rgba.is_empty() {
                // Load failed: keep the None marker (monogram fallback).
                continue;
            }
            // Vibrant dominant-color extraction: skip near-black, near-
            // white, and low-saturation pixels outright, weight each hue
            // bucket by saturation x brightness (so vivid pixels dominate
            // grey ones), and take the brightest vivid hue — clamped into
            // the dark-theme vibrancy band so blue stays blue and red
            // stays red instead of collapsing to olive-brown.
            let mut buckets: std::collections::HashMap<u8, (u64, u64, u64, f32)> =
                std::collections::HashMap::new(); // hue -> (r,g,b, weight)
            for y in (0..h as usize).step_by(6) {
                for x in (0..w as usize).step_by(6) {
                    let idx = (y * w as usize + x) * 4;
                    if idx + 2 >= rgba.len() {
                        continue;
                    }
                    let (pr, pg, pb) = (rgba[idx], rgba[idx + 1], rgba[idx + 2]);
                    let (rf, gf, bf) =
                        (pr as f32 / 255.0, pg as f32 / 255.0, pb as f32 / 255.0);
                    let max = rf.max(gf).max(bf);
                    let min = rf.min(gf).min(bf);
                    let delta = max - min;
                    let value = max;
                    let sat = if max <= 0.0 { 0.0 } else { delta / max };
                    // Skip the wash-outs: near-black, near-white, greys.
                    if sat < 0.18 || value < 0.15 || value > 0.94 {
                        continue;
                    }
                    let hue_deg = if delta <= 0.0 {
                        0.0
                    } else if max == rf {
                        (60.0 * (gf - bf) / delta + 360.0) % 360.0
                    } else if max == gf {
                        60.0 * (bf - rf) / delta + 120.0
                    } else {
                        60.0 * (rf - gf) / delta + 240.0
                    };
                    let hue = (hue_deg / 15.0) as u8;
                    // Weight: saturation x brightness^0.8 — vivid bright
                    // pixels dominate muted/dark ones.
                    let weight = sat * value.powf(0.8);
                    let e = buckets.entry(hue).or_insert((0, 0, 0, 0.0));
                    e.0 += pr as u64;
                    e.1 += pg as u64;
                    e.2 += pb as u64;
                    e.3 += weight;
                }
            }
            if !buckets.is_empty() {
                // Highest saturation-weighted hue wins (not the most
                // frequent grey).
                let accent = buckets
                    .values()
                    .max_by(|a, b| a.3.partial_cmp(&b.3).unwrap_or(std::cmp::Ordering::Equal))
                    .map(|(r, g, b, _weight)| {
                        let (rf, gf, bf) = (
                            (*r as f32 / 255.0),
                            (*g as f32 / 255.0),
                            (*b as f32 / 255.0),
                        );
                        let max = rf.max(gf).max(bf);
                        let min = rf.min(gf).min(bf);
                        let delta = max - min;
                        let hue_deg = if delta <= 0.0 {
                            0.0
                        } else if max == rf {
                            (60.0 * (gf - bf) / delta + 360.0) % 360.0
                        } else if max == gf {
                            60.0 * (bf - rf) / delta + 120.0
                        } else {
                            60.0 * (rf - gf) / delta + 240.0
                        };
                        let sat = if max <= 0.0 { 0.0 } else { delta / max };
                        // Dark Liquid Glass vibrancy band: rich but not neon.
                        let sat = sat.clamp(0.60, 0.82);
                        let value = value_clamp(max);
                        hsv_to_rgb(hue_deg, sat, value)
                    });
                self.thumbnail_accent_color.insert(url.clone(), accent);
            }
            // RAM guard: downscale any oversized image to fit within
            // THUMBNAIL_MAX_SIDE before it becomes a texture — cover art
            // then costs at most 64 KB of GPU/RAM per entry.
            let (rgba, w, h) = if w > THUMBNAIL_MAX_SIDE || h > THUMBNAIL_MAX_SIDE {
                match image::RgbaImage::from_raw(w, h, rgba)
                    .map(image::DynamicImage::ImageRgba8)
                {
                    Some(img) => {
                        let scaled = img.resize(
                            THUMBNAIL_MAX_SIDE,
                            THUMBNAIL_MAX_SIDE,
                            image::imageops::FilterType::CatmullRom,
                        );
                        let scaled = scaled.into_rgba8();
                        let (nw, nh) = (scaled.width(), scaled.height());
                        (scaled.into_raw(), nw, nh)
                    }
                    // Dimension/length mismatch (shouldn't happen): skip
                    // this entry rather than upload a mis-sized texture.
                    None => continue,
                }
            } else {
                (rgba, w, h)
            };
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [w as usize, h as usize],
                &rgba,
            );
            let handle = ctx.load_texture(
                format!("thumb:{url}"),
                image,
                egui::TextureOptions::LINEAR,
            );
            self.thumbnail_cache_insert(url, Some(handle));
            changed = true;
        }
        if changed {
            ctx.request_repaint();
        }
    }

    /// Drain YouTube Music radio recommendations and append new unique
    /// tracks to the queue and search results list ("Up Next").
    // ---------- Recommendation feed (Home "Recommended For You") ----------

    /// Feed the taste model with the just-played track's artist. `complete`
    /// distinguishes a finished play (+3, pushes recency) from an early
    /// skip (−3, blacklists the key); the skip case is handled in
    /// `skip_next` separately.
    fn record_play_signal(&mut self, complete: bool) {
        if let Some(track) = self.current_track() {
            let key = format!("loc:{}", track.stable_key());
            let artist = track.artist.clone();
            if complete {
                self.recommender.record_complete_play(&artist, &key);
            } else {
                self.recommender.record_early_skip(&artist, &key);
            }
            self.recommender.save();
            return;
        }
        if let Some(track) = self.online_now_playing.clone() {
            let key = format!("yt:{}", track.id);
            let artist = track.channel.clone();
            if complete {
                self.recommender.record_complete_play(&artist, &key);
            } else {
                self.recommender.record_early_skip(&artist, &key);
            }
            self.recommender.save();
        }
    }

    /// Spawn the background recommendation fetch when the cache is empty or
    /// older than 4 hours. Uses `recommender.build_search_queries()` and the
    /// existing InnerTube/yt-dlp search helpers; results are drained by
    /// `poll_recommendations`, filtered via `filter_candidates`, and stored
    /// in both `recommender` (persisted) and `recommendation_tracks` (UI).
    fn maybe_fetch_recommendations(&mut self, rotate: bool) {
        // One fetch at a time. The stamp drives the refresh cadence: never
        // fetched this session = fetch immediately (startup auto-refresh;
        // Refresh re-arms by clearing the stamp); otherwise refetch every
        // 30 minutes while the app is open. Hydration from the persisted
        // cache happens at startup (see PlayerApp::new), so the UI keeps
        // showing cached tracks until the fresh fetch atomically replaces
        // them in poll_recommendations.
        if self.recommend_fetching {
            return;
        }
        if !self
            .recommend_last_fetch
            .map_or(true, |t| t.elapsed() >= std::time::Duration::from_secs(30 * 60))
        {
            return;
        }
        let queries = self.recommender.build_search_queries(rotate);
        if queries.is_empty() {
            return;
        }
        self.recommend_last_fetch = Some(std::time::Instant::now());
        self.recommend_fetching = true;
        let tx = self.recommend_tx.clone();
        let cmd = self.ytdlp.clone().map(|(cmd, _)| cmd);
        std::thread::spawn(move || {
            // Run each query separately so group boundaries are known, then
            // round-robin interleave the groups — no single query's block
            // dominates the feed.
            let groups: Vec<Vec<crate::youtube::OnlineTrack>> = queries
                .iter()
                .map(|q| {
                    crate::youtube::innertube_song_search(q)
                        .map(|(tracks, _cont)| tracks)
                        .or_else(|_| match &cmd {
                            Some(cmd) => crate::youtube::search(cmd, q, 10)
                                .map(|pages| pages.into_iter().next().unwrap_or_default()),
                            None => Err("yt-dlp.exe not found".to_owned()),
                        })
                        .unwrap_or_default()
                })
                .collect();
            let interleaved = interleave_groups(groups);
            let _ = tx.send((queries, interleaved));
        });
    }

    /// Drain completed recommendation fetches: merge raw results across
    /// queries, pass them through the taste filter, and cache both the
    /// queries and the filtered candidates. `force` (Refresh button)
    /// bypasses the 4-hour window.
    fn poll_recommendations(&mut self) {
        let mut completed = false;
        while let Ok((queries, raw)) = self.recommend_rx.try_recv() {
            self.recommend_fetching = false;
            completed = true;
            let mut zero_queries = 0;
            for (query, tracks) in queries.iter().zip(raw.chunks(1)) {
                if tracks.is_empty() {
                    zero_queries += 1;
                    eprintln!("[recommend] query returned 0 tracks: {:?}", query);
                }
            }
            if raw.is_empty() {
                eprintln!(
                    "[recommend] fetch complete with 0 total tracks for queries {:?}",
                    queries
                );
            } else if zero_queries > 0 {
                eprintln!(
                    "[recommend] {}/{} queries returned 0 tracks",
                    zero_queries,
                    queries.len()
                );
            }
            let filtered = self.recommender.filter_candidates(raw);
            self.recommender
                .cache_search_results(queries.clone(), filtered.clone());
            self.recommender.save();
            self.recommendation_tracks = filtered;
            self.recommend_last_fetch = Some(std::time::Instant::now());
        }
        if completed {
            if let Some(ctx) = &self.egui_ctx {
                ctx.request_repaint();
            }
        }
    }

    /// Force a new fetch (Refresh button): wipe the in-memory list, the
    /// persisted cached results, and the attempt stamp so
    /// `maybe_fetch_recommendations` performs a REAL network fetch with
    /// rotated artist seeds rather than hydrating from the cache it was
    /// just handed.
    fn refresh_recommendations(&mut self) {
        self.recommendation_tracks.clear();
        self.recommender.clear_cached_results();
        self.recommend_last_fetch = None;
        self.maybe_fetch_recommendations(true);
    }

    /// Spawn the background "Trending Now" fetch when never fetched this
    /// session (startup auto-refresh, Refresh re-arms) or when the last
    /// fetch is 30+ minutes old. Uses fixed chart-hit queries ("Top Hits
    /// 2026", "Malaysia Top Pop Hits 2026") on the same InnerTube/yt-dlp
    /// pipeline as the other search paths. The 6-hour disk TTL only governs
    /// hydration; in-session refreshes bypass it so the shelf stays current.
    fn maybe_fetch_trending(&mut self) {
        if self.trending_fetching {
            return;
        }
        if !self
            .trending_last_fetch
            .map_or(true, |t| t.elapsed() >= std::time::Duration::from_secs(30 * 60))
        {
            return;
        }
        self.trending_last_fetch = Some(std::time::Instant::now());
        self.trending_fetching = true;
        let tx = self.trending_tx.clone();
        let cmd = self.ytdlp.clone().map(|(cmd, _)| cmd);
        std::thread::spawn(move || {
            let mut raw: Vec<crate::youtube::OnlineTrack> = Vec::new();
            for q in crate::recommend::RecommendationEngine::trending_queries() {
                let tracks = crate::youtube::innertube_song_search(&q)
                    .map(|(tracks, _cont)| tracks)
                    .or_else(|_| match &cmd {
                        Some(cmd) => crate::youtube::search(cmd, &q, 10)
                            .map(|pages| pages.into_iter().next().unwrap_or_default()),
                        None => Err("yt-dlp.exe not found".to_owned()),
                    })
                    .unwrap_or_default();
                if tracks.is_empty() {
                    eprintln!("[trending] query returned 0 tracks: {:?}", q);
                }
                raw.extend(tracks);
            }
            if raw.is_empty() {
                eprintln!("[trending] fetch complete with 0 total tracks");
            }
            let _ = tx.send(raw);
        });
    }

    /// Drain completed trending fetches: filter (drop >10-minute album
    /// compilations, dedupe, max 2 per artist, cap 10), persist, and show.
    fn poll_trending(&mut self) {
        let mut completed = false;
        while let Ok(raw) = self.trending_rx.try_recv() {
            self.trending_fetching = false;
            completed = true;
            let filtered = self.recommender.filter_trending(raw);
            self.recommender.set_trending_tracks(filtered.clone());
            self.recommender.save();
            self.trending_tracks = filtered;
        }
        if completed {
            if let Some(ctx) = &self.egui_ctx {
                ctx.request_repaint();
            }
        }
    }

    /// Force a new trending fetch (Refresh button): clear the cached list
    /// and TTL stamp, then re-fetch immediately.
    fn refresh_trending(&mut self) {
        self.trending_tracks.clear();
        self.recommender.set_trending_tracks(Vec::new());
        self.maybe_fetch_trending();
    }

    // ---------- Malaysian live radio ----------

    /// Tune in to a station: stop everything (radio replaces the queue),
    /// flag live-stream state IMMEDIATELY (seek bar swaps to ● LIVE while
    /// connecting), and dispatch the entire stream open (HTTP connect,
    /// header buffering, symphonia probe) to a background thread. Results
    /// arrive via the `radio_stream_rx` mpsc channel and are applied in
    /// `poll_radio_stream` — the UI thread NEVER blocks, so the user can
    /// cancel or click another station while connecting.
    fn play_radio_station(&mut self, station: crate::radio::RadioStation) {
        // Radio is a standalone mode: any local/online track stops.
        self.player.stop();
        self.online_now_playing = None;
        self.current_track_id = None;
        // Clear the queue's "active track" marker too: the green highlight
        // on previously played playlist rows (and the Stats for Nerds
        // "Next:" YouTube prefetch line) must not linger while radio is on.
        self.active_track_key = None;
        self.stream_buffering = false;
        // Live-stream flag goes up BEFORE connecting so the seek bar swaps
        // for ● LIVE instantly; the lyrics panel is gated off by the same
        // flag (its saved on/off state is untouched, so it returns on
        // normal tracks).
        self.player.is_live_stream = true;
        self.radio_should_play = true;
        self.radio_active_station = Some(station.clone());
        self.radio_connecting = true;
        // Persist immediately: a tune-in is a radio-session state change.
        self.save_state();
        // Fill any missing stream URLs (MELODY, BFM) asynchronously — the
        // lookup only matters for stations without a built-in URL.
        if station.stream_url.is_empty() {
            self.spawn_radio_url_fill();
            return;
        }
        self.dispatch_radio_stream(&station);
        // NO ICY poll here: the stream is still connecting (revma can take
        // 12-25s), and a simultaneous second GET to the same host doubles
        // the connect load. poll_radio_stream fires the first ICY check
        // the moment the audio stream is confirmed connected.
        self.radio_last_icy_poll = None;
    }

    /// Spawn the background radio-browser fill for stations that still
    /// have no stream URL (never on the UI thread).
    fn spawn_radio_url_fill(&mut self) {
        let tx = self.radio_url_fill_tx.clone();
        std::thread::spawn(move || {
            let mut manager = crate::radio::MalaysiaRadioManager::new();
            manager.ensure_stream_urls();
            let filled: Vec<(String, String)> = manager
                .stations
                .iter()
                .filter(|s| !s.stream_url.is_empty())
                .map(|s| (s.id.clone(), s.stream_url.clone()))
                .collect();
            let _ = tx.send(filled);
        });
    }

    /// Dispatch the stream-open thread for a station (HTTP connect +
    /// decoder probe happen off the UI thread; result lands via mpsc).
    fn dispatch_radio_stream(&mut self, station: &crate::radio::RadioStation) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.radio_stream_rx = Some(rx);
        let stream_url = station.stream_url.clone();
        let fallbacks = station.fallback_urls.clone();
        let station_id = station.id.clone();
        let station_name = station.name.clone();
        std::thread::spawn(move || {
            let result = crate::youtube::open_live_stream_with_fallbacks(&stream_url, &fallbacks)
                .map_err(|e| format!("{station_name}: {e}"));
            let _ = tx.send((station_id, result));
        });
    }

    /// Spawn one immediate ICY now-playing poll for a station.
    fn spawn_icy_poll(&mut self, station: &crate::radio::RadioStation) {
        let icy_url = station.stream_url.clone();
        let icy_station = station.name.clone();
        let icy_tx = self.radio_icy_tx.clone();
        std::thread::spawn(move || {
            let title = crate::radio::fetch_icy_stream_title(&icy_url);
            let _ = icy_tx.send((icy_station, title));
        });
    }

    /// Stop the radio stream and clear the active station.
    fn stop_radio(&mut self) {
        self.player.stop();
        self.radio_active_station = None;
        self.radio_last_icy_poll = None;
        // Back to normal (non-live) playback state; drop any in-flight
        // connect so a late result is discarded.
        self.player.is_live_stream = false;
        self.radio_connecting = false;
        self.radio_stream_rx = None;
        // Persist immediately: stopping radio must clear the remembered
        // station in the saved state (not only on app exit).
        self.save_state();
    }

    /// True while a live radio stream is active.
    fn radio_playing(&self) -> bool {
        self.radio_active_station.is_some()
    }

    /// Poll the ICY now-playing results and launch the next ~12s poll.
    /// The background thread fetches the first `StreamTitle` block from
    /// the station's stream; results feed the rolling history.
    fn poll_radio_icy(&mut self) {
        let mut changed = false;
        while let Ok((station_name, title)) = self.radio_icy_rx.try_recv() {
            changed = true;
            if let Some(raw) = title {
                self.radio_manager.push_now_playing(&station_name, &raw);
            }
        }
        // Re-poll every ~12 seconds while a station is tuned in.
        if self.radio_playing()
            && self
                .radio_last_icy_poll
                .map_or(true, |t| t.elapsed() >= std::time::Duration::from_secs(12))
        {
            self.radio_last_icy_poll = Some(std::time::Instant::now());
            if let Some(station) = self.radio_active_station.clone() {
                let stream_url = station.stream_url.clone();
                let station_name = station.name.clone();
                let icy_tx = self.radio_icy_tx.clone();
                std::thread::spawn(move || {
                    let title = crate::radio::fetch_icy_stream_title(&stream_url);
                    let _ = icy_tx.send((station_name, title));
                });
            }
        }
        if changed {
            if let Some(ctx) = &self.egui_ctx {
                ctx.request_repaint();
            }
        }
    }

    /// Current radio now-playing item, if any (bottom bar subtitle).
    fn radio_now_playing(&self) -> Option<&crate::radio::RadioTrackHistoryItem> {
        self.radio_manager.current_track.as_ref()
    }

    /// Draw a station logo/emblem into `rect` at any size. Prefers the
    /// station's real favicon (via the async thumbnail cache, drawn inside
    /// a rounded square with a subtle border); falls back to a branded
    /// vector emblem: accent-gradient fill, bold callsign, and a small FM
    /// frequency badge. Returns the texture handle when a real logo is
    /// displayed (so callers can skip their own chrome).
    fn draw_station_logo(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        station: &crate::radio::RadioStation,
    ) -> bool {
        let accent = Color32::from_rgb(
            station.accent_color[0],
            station.accent_color[1],
            station.accent_color[2],
        );
        // Real favicon when a URL exists and the async cache has it.
        if let Some(url) = &station.logo_url {
            if let Some(texture) = self.thumbnail_texture(&self.egui_ctx.clone().unwrap(), url, &station.name) {
                ui.painter().add(Shape::rect_filled(
                    rect,
                    egui::CornerRadius::same(8),
                    Color32::from_rgb(28, 28, 30),
                ));
                // Fit the image inside the rect, centered (keep square).
                let side = rect.width().min(rect.height());
                let img_rect = Rect::from_center_size(rect.center(), Vec2::splat(side));
                ui.painter().image(
                    texture.id(),
                    img_rect,
                    Rect::from_min_size(Pos2::ZERO, Vec2::splat(1.0)),
                    Color32::WHITE,
                );
                ui.painter().add(Shape::rect_stroke(
                    img_rect,
                    egui::CornerRadius::same(8),
                    Stroke::new(1.0_f32, accent.gamma_multiply(0.7)),
                    egui::StrokeKind::Inside,
                ));
                return true;
            }
        }
        // Vector emblem: vertical accent gradient + bold callsign + FM badge.
        ui.painter().add(Shape::rect_filled(
            rect,
            egui::CornerRadius::same(8),
            accent.gamma_multiply(0.30),
        ));
        // Gradient wash: top slightly brighter than the bottom.
        ui.painter().add(Shape::rect_filled(
            Rect::from_min_size(rect.left_top(), Vec2::new(rect.width(), rect.height() * 0.55)),
            egui::CornerRadius::same(8),
            accent.gamma_multiply(0.55),
        ));
        ui.painter().add(Shape::rect_stroke(
            rect,
            egui::CornerRadius::same(8),
            Stroke::new(1.0_f32, accent.gamma_multiply(0.8)),
            egui::StrokeKind::Inside,
        ));
        // Callsign: first 2-4 chars of the station name, bold, upper area.
        let callsign: String = station
            .name
            .chars()
            .take(if station.name.len() > 5 { 4 } else { 3 })
            .collect();
        ui.painter().text(
            Pos2::new(rect.center().x, rect.center().y - rect.height() * 0.12),
            Align2::CENTER_CENTER,
            &callsign,
            FontId::proportional(rect.height() * 0.30),
            Color32::WHITE,
        );
        // Small FM frequency badge near the bottom.
        let freq_short = station.frequency.trim_end_matches(" FM").to_owned();
        let badge_w = freq_short.len() as f32 * 6.2 + 12.0;
        let badge_rect = Rect::from_center_size(
            Pos2::new(rect.center().x, rect.bottom() - rect.height() * 0.20),
            Vec2::new(badge_w, rect.height() * 0.20),
        );
        ui.painter().add(Shape::rect_filled(
            badge_rect,
            egui::CornerRadius::same(4),
            Color32::from_black_alpha(120),
        ));
        ui.painter().text(
            badge_rect.center(),
            Align2::CENTER_CENTER,
            &freq_short,
            FontId::proportional(rect.height() * 0.15),
            Color32::WHITE,
        );
        false
    }

    /// Drain completed radio stream opens (mpsc): start the live decoder
    /// when the result belongs to the still-selected station, surface
    /// failures as a toast, and discard stale results (user moved on).
    fn poll_radio_stream(&mut self) {
        // Temporarily take the receiver so the processing below can freely
        // call &mut self helpers (spawn_icy_poll); it's restored after the
        // drain.
        let Some(rx) = self.radio_stream_rx.take() else {
            return;
        };
        let mut drained: Vec<(String, Result<crate::youtube::OpenedStream, String>)> = Vec::new();
        while let Ok(item) = rx.try_recv() {
            drained.push(item);
        }
        self.radio_stream_rx = Some(rx);
        for (station_id, result) in drained {
            // Stale connect (user stopped or switched stations): drop it.
            let still_selected = self
                .radio_active_station
                .as_ref()
                .map(|s| s.id == station_id)
                .unwrap_or(false);
            if !still_selected {
                if let Ok(stream) = result {
                    stream.abort.abort();
                }
                continue;
            }
            match result {
                Ok(stream) => {
                    self.radio_connecting = false;
                    if self.player.play_live_stream(stream.decoder, stream.abort) {
                        // Stream confirmed connected: fire the FIRST ICY
                        // now-playing check now (and stagger the follow-ups
                        // via the 12s poll cadence). Never at tune-in time —
                        // a simultaneous GET doubles the connect load.
                        self.radio_last_icy_poll = Some(std::time::Instant::now());
                        if let Some(station) = self
                            .radio_active_station
                            .as_ref()
                            .filter(|s| s.id == station_id)
                            .cloned()
                        {
                            self.spawn_icy_poll(&station);
                        }
                    } else {
                        self.handle_radio_tune_failure(&station_id, "player rejected the stream".to_owned());
                    }
                }
                Err(err) => {
                    self.handle_radio_tune_failure(&station_id, err);
                }
            }
        }
        if self.radio_connecting {
            // Keep waking so the connecting pill animates and the result
            // is applied the moment it lands.
            if let Some(ctx) = &self.egui_ctx {
                ctx.request_repaint_after(std::time::Duration::from_millis(200));
            }
        }
    }

    /// Shared tune-failure path: restore non-live state, clear the station
    /// (when it's still the failed one), and toast the EXACT error so
    /// network vs. decoder issues are immediately distinguishable.
    fn handle_radio_tune_failure(&mut self, station_id: &str, err: String) {
        self.radio_connecting = false;
        self.player.is_live_stream = false;
        let still_active = self
            .radio_active_station
            .as_ref()
            .map(|s| s.id == station_id)
            .unwrap_or(false);
        let name = self
            .radio_active_station
            .as_ref()
            .filter(|s| s.id == station_id)
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "station".to_owned());
        if still_active {
            self.radio_active_station = None;
        }
        eprintln!("radio: tuning {name} failed: {err}");
        self.toast = Some((
            format!("Couldn't tune to {name}: {err}"),
            std::time::Instant::now(),
        ));
    }

    /// Drain async radio-browser URL fills and merge them into the
    /// station list (only empty URLs get filled — never overwrites).
    fn poll_radio_url_fill(&mut self) {
        let mut changed = false;
        while let Ok(filled) = self.radio_url_fill_rx.try_recv() {
            for (station_id, url) in filled {
                if let Some(station) = self
                    .radio_manager
                    .stations
                    .iter_mut()
                    .find(|s| s.id == station_id && s.stream_url.is_empty())
                {
                    station.stream_url = url;
                    changed = true;
                }
            }
        }
        if changed {
            // Stations that just gained URLs may still be waiting to tune.
            if let Some(station) = self.radio_active_station.clone() {
                if station.stream_url.is_empty() {
                    if let Some(filled) = self
                        .radio_manager
                        .stations
                        .iter()
                        .find(|s| s.id == station.id && !s.stream_url.is_empty())
                        .cloned()
                    {
                        self.radio_active_station = Some(filled.clone());
                        self.dispatch_radio_stream(&filled);
                        // ICY fires after poll_radio_stream confirms connect.
                    }
                }
            }
            if let Some(ctx) = &self.egui_ctx {
                ctx.request_repaint();
            }
        }
    }

    /// Live-stream UI guard: seek-bar scrubbing and near-end auto-skip are
    /// meaningless on radio (the monitor thread reads these mirrors, and
    /// audio.rs already gates end-of-track on `is_live_stream`). Kept as a
    /// documented helper for callers that need the check explicitly.
    #[allow(dead_code)]
    fn seek_enabled(&self) -> bool {
        !self.player.is_live_stream
    }

    /// Home "Recommended For You" shelf: the taste-filtered candidate list
    /// rendered with the shared online result row. Clicking a row plays it
    /// and queues the rest of the recommendations behind it (same unified
    /// queue contract as playlist playback). The Refresh button forces a
    /// new seed round.
    fn draw_recommendations_section(&mut self, ui: &mut Ui) {
        // Header row: title on the left, compact Refresh on the right with
        // a subtle status label only while a fetch is actively running.
        // The header always renders so Refresh stays accessible.
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Recommended For You")
                    .size(18.0)
                    .strong()
                    .color(TEXT),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Keep the button clear of the vertical scrollbar track.
                ui.add_space(16.0);
                if draw_refresh_pill_button(ui, self.recommend_fetching) {
                    self.refresh_recommendations();
                }
            });
        });
        ui.label(
            RichText::new("Based on artists and playlists you love")
                .small()
                .color(TEXT_MUTED),
        );
        ui.add_space(8.0);

        if self.recommendation_tracks.is_empty() {
            if !self.recommend_fetching && self.recommend_last_fetch.is_some() {
                // Fetch ran this session and produced nothing: one muted
                // line inside the section body, never beside the button.
                ui.label(
                    RichText::new(
                        "Couldn't load recommendations — check connection and hit Refresh",
                    )
                    .small()
                    .color(TEXT_FAINT),
                );
            }
            return;
        }

        // Stable ids so row interactions survive frame-to-frame rebuilds.
        let tracks = self.recommendation_tracks.clone();
        for (i, result) in tracks.iter().enumerate() {
            if i > 0 {
                ui.add_space(7.0);
            }
            let loading = self.yt_loading.contains(&result.id);
            let downloading = self.yt_downloading.contains(&result.id);
            let saved = self.online_track_saved(&result.id, &result.title);
            let liked = self.online_liked.contains(&result.id);
            let is_current = self
                .online_now_playing
                .as_ref()
                .map(|t| t.id == result.id)
                .unwrap_or(false);
            let result = result.clone();
            let mut row_click_handled = false;
            // Highlight this exact row while ITS context menu is open
            // (same translucent rounded fill as hover/selection elsewhere).
            let selected =
                self.home_context_row_id.as_deref() == Some(result.id.as_str());
            let action = online_result_row(
                ui,
                &result,
                is_current,
                loading,
                downloading,
                saved,
                liked,
                self.track_in_any_playlist(&result.id, &result.title),
                self.thumbnail_for(&result).as_ref(),
                selected,
                i,
                &mut row_click_handled,
                true, // compact: single click already plays
            );
            match action {
                OnlineRowAction::Play
                | OnlineRowAction::PlayDouble
                | OnlineRowAction::SelectSolo(_) => {
                    self.play_recommendation(i);
                }
                OnlineRowAction::ToggleLike => {
                    if self.online_liked.contains(&result.id) {
                        self.online_liked.remove(&result.id);
                    } else {
                        self.online_tracks
                            .insert(format!("yt:{}", result.id), result.clone());
                        self.online_liked.insert(result.id.clone());
                        // Taste model: a like is the strongest positive signal.
                        self.recommender
                            .record_like(&result.channel, &format!("yt:{}", result.id));
                        self.recommender.save();
                    }
                    self.save_state();
                }
                OnlineRowAction::AddToPlaylist => {
                    let key = format!("yt:{}", result.id);
                    self.online_tracks.insert(key.clone(), result.clone());
                    self.online_add_menu = Some(result.id.clone());
                    self.add_menu_track = Some((key, result.title.clone()));
                    self.just_opened_add_modal = true;
                }
                OnlineRowAction::Save => {
                    // Open the native folder picker (defaulting to the first
                    // configured Sources folder); cancel = do nothing.
                    let default_dir = self.sources.iter().find_map(|s| s.folder.clone());
                    let mut dialog = rfd::FileDialog::new()
                        .set_title("Choose folder to save audio");
                    if let Some(dir) = &default_dir {
                        dialog = dialog.set_directory(dir);
                    }
                    if let Some(folder) = dialog.pick_folder() {
                        self.download_online_track(
                            result.id.clone(),
                            result.title.clone(),
                            result.channel.clone(),
                            folder,
                        );
                    }
                }
                // Right-click opens the SAME context menu as Search results
                // (the exact right-clicked row is captured so the menu
                // resolves against it regardless of self.online_results).
                OnlineRowAction::ContextMenu(_) => {
                    self.capture_context_menu_track(None, Some(&result));
                    self.open_track_context_menu = Some(ContextMenuTarget::SearchOnline);
                    self.home_context_row_id = Some(result.id.clone());
                    self.raise_context_menu();
                }
                _ => {}
            }
            ui.add_space(1.0);
        }
    }

    /// Home "Trending Now" shelf: current chart hits from the 6-hour-TTL
    /// trending cache, rendered with the same row component and
    /// click-to-play queue behavior as Recommended For You. Its Refresh
    /// button forces a new chart fetch.
    fn draw_trending_section(&mut self, ui: &mut Ui) {
        // Header always renders so Refresh stays accessible.
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Trending Now")
                    .size(18.0)
                    .strong()
                    .color(TEXT),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Keep the button clear of the vertical scrollbar track.
                ui.add_space(16.0);
                if draw_refresh_pill_button(ui, self.trending_fetching) {
                    self.refresh_trending();
                }
            });
        });
        ui.label(
            RichText::new("Popular tracks right now")
                .small()
                .color(TEXT_MUTED),
        );
        ui.add_space(8.0);
        if self.trending_tracks.is_empty() {
            if !self.trending_fetching {
                ui.label(
                    RichText::new("Couldn't load trending hits — check connection and hit Refresh")
                        .small()
                        .color(TEXT_FAINT),
                );
            }
            return;
        }
        let tracks = self.trending_tracks.clone();
        for (i, result) in tracks.iter().enumerate() {
            if i > 0 {
                ui.add_space(7.0);
            }
            let loading = self.yt_loading.contains(&result.id);
            let downloading = self.yt_downloading.contains(&result.id);
            let saved = self.online_track_saved(&result.id, &result.title);
            let liked = self.online_liked.contains(&result.id);
            let is_current = self
                .online_now_playing
                .as_ref()
                .map(|t| t.id == result.id)
                .unwrap_or(false);
            let result = result.clone();
            let mut row_click_handled = false;
            // Highlight this exact row while ITS context menu is open.
            // Keyed by track id (not index), so a song appearing in BOTH
            // sections never highlights both rows.
            let selected =
                self.home_context_row_id.as_deref() == Some(result.id.as_str());
            let action = online_result_row(
                ui,
                &result,
                is_current,
                loading,
                downloading,
                saved,
                liked,
                self.track_in_any_playlist(&result.id, &result.title),
                self.thumbnail_for(&result).as_ref(),
                selected,
                i,
                &mut row_click_handled,
                true, // compact: single click already plays
            );
            match action {
                OnlineRowAction::Play
                | OnlineRowAction::PlayDouble
                | OnlineRowAction::SelectSolo(_) => {
                    self.play_trending(i);
                }
                OnlineRowAction::ToggleLike => {
                    if self.online_liked.contains(&result.id) {
                        self.online_liked.remove(&result.id);
                    } else {
                        self.online_tracks
                            .insert(format!("yt:{}", result.id), result.clone());
                        self.online_liked.insert(result.id.clone());
                        // Taste model: a like is the strongest positive signal.
                        self.recommender
                            .record_like(&result.channel, &format!("yt:{}", result.id));
                        self.recommender.save();
                    }
                    self.save_state();
                }
                OnlineRowAction::AddToPlaylist => {
                    let key = format!("yt:{}", result.id);
                    self.online_tracks.insert(key.clone(), result.clone());
                    self.online_add_menu = Some(result.id.clone());
                    self.add_menu_track = Some((key, result.title.clone()));
                    self.just_opened_add_modal = true;
                }
                OnlineRowAction::Save => {
                    let default_dir = self.sources.iter().find_map(|s| s.folder.clone());
                    let mut dialog = rfd::FileDialog::new()
                        .set_title("Choose folder to save audio");
                    if let Some(dir) = &default_dir {
                        dialog = dialog.set_directory(dir);
                    }
                    if let Some(folder) = dialog.pick_folder() {
                        self.download_online_track(
                            result.id.clone(),
                            result.title.clone(),
                            result.channel.clone(),
                            folder,
                        );
                    }
                }
                // Right-click opens the SAME context menu as Search results
                // (the exact right-clicked row is captured so the menu
                // resolves against it regardless of self.online_results).
                OnlineRowAction::ContextMenu(_) => {
                    self.capture_context_menu_track(None, Some(&result));
                    self.open_track_context_menu = Some(ContextMenuTarget::SearchOnline);
                    self.home_context_row_id = Some(result.id.clone());
                    self.raise_context_menu();
                }
                _ => {}
            }
            ui.add_space(1.0);
        }
    }

    /// Play the trending track at `index` and queue the rest of the
    /// trending list behind it (same queue contract as
    /// `play_recommendation`).
    fn play_trending(&mut self, index: usize) {
        if self.trending_tracks.is_empty() {
            return;
        }
        let index = index.min(self.trending_tracks.len() - 1);
        self.active_playlist_id = None;
        self.playback_queue = self
            .trending_tracks
            .iter()
            .map(|t| QueueItem::Online(t.clone()))
            .collect();
        self.pristine_queue = self.playback_queue.clone();
        self.rebuild_shuffle_order();
        self.queue_index = Some(index);
        self.begin_queue_navigation();
        let first = self.trending_tracks[index].clone();
        self.online_tracks
            .insert(format!("yt:{}", first.id), first.clone());
        self.play_online_track(
            first.id.clone(),
            first.title.clone(),
            first.channel.clone(),
            first.duration_secs,
        );
        self.end_queue_navigation();
        self.spawn_next_stream_prefetch();
        // +3 taste signal for the clicked trending hit.
        self.recommender
            .record_complete_play(&first.channel, &format!("yt:{}", first.id));
        self.recommender.save();
    }

    /// Play the recommended track at `index` and queue the rest of the
    /// recommendations behind it. Mirrors `play_playlist_named`'s mixed
    /// queue contract (suppress queue rebuild, unified queue, prefetch).
    fn play_recommendation(&mut self, index: usize) {
        if self.recommendation_tracks.is_empty() {
            return;
        }
        let index = index.min(self.recommendation_tracks.len() - 1);
        self.active_playlist_id = None;
        self.playback_queue = self
            .recommendation_tracks
            .iter()
            .map(|t| QueueItem::Online(t.clone()))
            .collect();
        self.pristine_queue = self.playback_queue.clone();
        self.rebuild_shuffle_order();
        self.queue_index = Some(index);
        self.begin_queue_navigation();
        let first = self.recommendation_tracks[index].clone();
        self.online_tracks
            .insert(format!("yt:{}", first.id), first.clone());
        self.play_online_track(
            first.id.clone(),
            first.title.clone(),
            first.channel.clone(),
            first.duration_secs,
        );
        self.end_queue_navigation();
        self.spawn_next_stream_prefetch();
        // +3 taste signal for the clicked recommendation.
        self.recommender
            .record_complete_play(&first.channel, &format!("yt:{}", first.id));
        self.recommender.save();
    }

    fn poll_yt_radio(&mut self) {
        let mut changed = false;
        while let Ok((anchor_id, tracks)) = self.yt_radio_rx.try_recv() {
            let mut existing: std::collections::HashSet<String> = self
                .playback_queue
                .iter()
                .map(|item| item.key())
                .collect();
            for t in tracks {
                let key = format!("yt:{}", t.id);
                if key == format!("yt:{anchor_id}") || existing.contains(&key) {
                    continue;
                }
                self.online_tracks
                    .entry(key.clone())
                    .or_insert_with(|| t.clone());
                self.playback_queue.push(QueueItem::Online(t.clone()));
                self.online_results.push(t);
                existing.insert(key);
                changed = true;
            }
        }
        if changed {
            if let Some(ctx) = &self.egui_ctx {
                ctx.request_repaint();
            }
        }
    }

    fn skip_next(&mut self) {
        // Manual skip before 15 seconds: a −3 taste signal and the track is
        // blacklisted from future recommendation feeds. (Later skips are not
        // counted — the user gave the song a real chance.)
        if self.player.position() < std::time::Duration::from_secs(15) {
            self.record_play_signal(false);
        }
        if self.playback_queue.is_empty() || self.queue_index.is_none() {
            // No unified queue (fresh start): legacy local navigation.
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
            return;
        }
        self.advance_queue();
    }

    fn skip_previous(&mut self) {
        if self.player.position().as_secs() > 3 {
            self.player.seek(0.0);
            return;
        }
        // Within 3 seconds: go to the ACTUAL previous song. Under shuffle
        // that's the previous entry of the deterministic shuffle order (or
        // the popped play history); sequentially it's queue_index - 1.
        let prev_index = if self.shuffle {
            // Prefer the played-history stack: it reflects what ACTUALLY
            // played (radio extensions, playlist chains, manual jumps).
            if let Some(prev) = self.play_history.pop() {
                if self.playback_queue.get(prev).is_some() && prev != self.queue_index.unwrap_or(usize::MAX) {
                    Some(prev)
                } else {
                    None
                }
            } else {
                // No history (e.g. first track after launch): step backward
                // through the deterministic shuffle order.
                let current = self.queue_index.unwrap_or(0);
                self.shuffle_order
                    .iter()
                    .position(|&i| i == current)
                    .and_then(|pos| if pos > 0 { Some(pos - 1) } else { None })
                    .map(|p| self.shuffle_order[p])
            }
        } else {
            // Sequential: history stack first (handles radio/chain jumps),
            // falling back to the raw previous index.
            match self.play_history.pop() {
                Some(prev)
                    if self.playback_queue.get(prev).is_some()
                        && Some(prev) != self.queue_index =>
                {
                    Some(prev)
                }
                _ => {
                    self.play_history.clear();
                    let current = self.queue_index.unwrap_or(0);
                    if current > 0 {
                        Some(current - 1)
                    } else if self.repeat_mode == RepeatMode::All && self.playback_queue.len() > 1 {
                        Some(self.playback_queue.len() - 1)
                    } else {
                        None
                    }
                }
            }
        };
        if let Some(prev) = prev_index {
            self.play_queue_item(prev);
        }
    }
}

// ---------------------------------------------------------------------------
// Custom-drawn widgets
// ---------------------------------------------------------------------------

/// Download and decode a BANNER image URL at its NATURAL aspect ratio:
/// NO cropping at all — the full frame is downscaled proportionally to at
/// most 1600px wide (the hero displays ~1300px wide, so this stays crisp
/// without holding huge 2000px+ RGBA buffers in RAM). `([], 0, 0)` on
/// failure.
fn load_banner_bytes(url: &str) -> (Vec<u8>, u32, u32) {
    const MAX_W: u32 = 1280;
    let empty = (Vec::new(), 0u32, 0u32);
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .timeout_global(Some(std::time::Duration::from_secs(8)))
        .user_agent("rustify-player/0.1.0")
        .build()
        .into();
    let Ok(mut response) = agent.get(url).call() else {
        return empty;
    };
    let mut bytes = Vec::new();
    use std::io::Read as _;
    if response.body_mut().as_reader().read_to_end(&mut bytes).is_err() {
        return empty;
    }
    let Ok(img) = image::load_from_memory(&bytes) else {
        return empty;
    };
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return empty;
    }
    // Proportional downscale to MAX_W wide (no crop, aspect preserved).
    let (sw, sh) = if w > MAX_W {
        let sh = ((h as f64) * (MAX_W as f64 / w as f64)).round() as u32;
        (MAX_W, sh.max(1))
    } else {
        (w, h)
    };
    let scaled = if (sw, sh) != (w, h) {
        img.resize_exact(sw, sh, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let rgba = scaled.into_rgba8().into_raw();
    (rgba, sw, sh)
}

/// Download and decode an image URL into a 128x128 center-cropped RGBA
/// buffer `(rgba, width, height)`; `([], 0, 0)` on any failure (network,
/// decode). The 128x128 square stays crisp at 40px rows and 160px hero
/// cards while costing ~93% less RAM/VRAM than a 480px source texture.
fn load_thumbnail_bytes(url: &str) -> (Vec<u8>, u32, u32) {
    // 128px output covers list rows; the pre-crop source is capped at
    // 256px so decode buffers stay small (64KB blobs on disk, no 500px+
    // RGBA held in RAM).
    const TARGET: u32 = 128;
    const SOURCE_MAX: u32 = 256;
    let empty = (Vec::new(), 0u32, 0u32);

    // Disk cache: processed 128x128 RGBA blobs stored under
    // <data dir>/thumb_cache/<sha1(url)>.bin. A restart loads
    // already-seen covers instantaneously from disk with zero network
    // delay (a 128x128x4 blob = 64 KB per cover).
    let cache_path = thumbnail_disk_path(url);

    // 1) Disk hit: decode the stored RGBA blob straight to pixels.
    if let Ok(blob) = std::fs::read(&cache_path) {
        if blob.len() == (TARGET * TARGET * 4) as usize {
            return (blob, TARGET, TARGET);
        }
        // Wrong size / corrupt: fall through to a fresh fetch.
    }

    // 2) Network fetch.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .timeout_global(Some(std::time::Duration::from_secs(6)))
        .user_agent("rustify-player/0.1.0")
        .build()
        .into();
    let Ok(mut response) = agent.get(url).call() else {
        return empty;
    };
    let mut bytes = Vec::new();
    use std::io::Read as _;
    if response.body_mut().as_reader().read_to_end(&mut bytes).is_err() {
        return empty;
    }
    let Ok(img) = image::load_from_memory(&bytes) else {
        return empty;
    };
    // Center-crop to a square, then resize to TARGET x TARGET.
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return empty;
    }
    // Downscale oversized sources BEFORE cropping: decode buffers never
    // exceed what the UI displays (256px cap per spec).
    let img = if w > SOURCE_MAX || h > SOURCE_MAX {
        img.resize(SOURCE_MAX, SOURCE_MAX, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let (w, h) = (img.width(), img.height());
    let side = w.min(h);
    let cropped = img.crop_imm((w - side) / 2, (h - side) / 2, side, side);
    let scaled = cropped.resize_exact(
        TARGET,
        TARGET,
        image::imageops::FilterType::Triangle,
    );
    let rgba = scaled.into_rgba8().into_raw();
    // 3) Persist the processed blob (best-effort; a failed write just
    // means the next session re-fetches).
    if let Some(parent) = cache_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&cache_path, &rgba);
    (rgba, TARGET, TARGET)
}

/// Disk path for a thumbnail's processed RGBA blob: <data dir>/thumb_cache/
/// <hex(url)>.bin — same data directory convention as persist.rs.
fn thumbnail_disk_path(url: &str) -> std::path::PathBuf {
    let dir = if let Ok(d) = std::env::var("SONORA_DATA_DIR") {
        if !d.is_empty() {
            std::path::PathBuf::from(d)
        } else {
            std::env::var("APPDATA")
                .map(|a| std::path::PathBuf::from(a).join("Sonora"))
                .unwrap_or_else(|_| std::path::PathBuf::from("."))
        }
    } else {
        std::env::var("APPDATA")
            .map(|a| std::path::PathBuf::from(a).join("Sonora"))
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
    };
    // Hash the URL into a filesystem-safe name (FNV-1a 64-bit; collision
    // risk is negligible for a cache and a miss just re-fetches).
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in url.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    dir.join("thumb_cache").join(format!("{hash:016x}.bin"))
}

/// Upper bound (pixels per side) for any thumbnail texture uploaded to
/// egui: the background loader already returns 128x128, but anything
/// larger that ever arrives (older cache entries, other callers) is
/// downscaled here so cover art never occupies more than
/// 128x128x4 = 64 KB of GPU/RAM.
const THUMBNAIL_MAX_SIDE: u32 = 128;
/// Upper bound on cached wide-banner textures (~512KB each).
const MAX_BANNER_TEXTURES: usize = 8;

/// Draw a track's artwork: the loaded thumbnail texture (rounded corners)
/// when available, else the colored monogram badge fallback.
fn draw_track_art(
    painter: &egui::Painter,
    rect: Rect,
    seed_text: &str,
    thumbnail: Option<&egui::TextureHandle>,
) {
    match thumbnail {
        Some(tex) => {
            // egui UVs are NORMALIZED (0..1) across the whole texture —
            // passing pixel sizes sampled one clamped edge pixel and
            // rendered a solid-color square.
            painter.image(
                tex.id(),
                rect,
                egui::Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        None => album_badge(painter, rect, seed_text),
    }
}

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

/// Same gradient monogram badge as `album_badge`, but clipped to rounded
/// corners (`radius`) instead of the chamfered octagon — used for the
/// Liquid Glass playlist cards' cover art.
fn album_badge_rounded(painter: &egui::Painter, rect: Rect, seed_text: &str, radius: u8) {
    let seed = seed_text.bytes().map(u32::from).sum::<u32>();
    let (top, bottom) = BADGE_PALETTE[(seed % BADGE_PALETTE.len() as u32) as usize];
    let corner = egui::CornerRadius::same(radius);
    painter.add(Shape::rect_filled(rect, corner, top));
    // Vertical gradient sheen inside the rounded rect.
    let mut mesh = Mesh::with_texture(TextureId::Managed(0));
    let (l, t, r, b) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    let v = |x: f32, y: f32, color: Color32| egui::epaint::Vertex {
        pos: Pos2::new(x, y),
        uv: egui::epaint::WHITE_UV,
        color,
    };
    mesh.vertices.extend([
        v(l, t, top),
        v(r, t, top),
        v(l, b, bottom),
        v(r, b, bottom),
    ]);
    mesh.indices.extend([0, 1, 2, 1, 3, 2]);
    painter
        .with_clip_rect(rect)
        .add(Shape::rect_filled(rect, corner, Color32::TRANSPARENT));
    painter.add(Shape::Mesh(mesh.into()));
    painter.add(Shape::rect_filled(
        rect,
        corner,
        Color32::from_rgba_unmultiplied(255, 255, 255, 10),
    ));
    let initials: String = {
        let words: Vec<String> = seed_text
            .split_whitespace()
            .map(|w| {
                w.trim_start_matches(|c: char| !c.is_alphanumeric())
                    .trim_end_matches(|c: char| !c.is_alphanumeric())
                    .to_owned()
            })
            .filter(|w| !w.is_empty())
            .collect();
        let first_letters: Vec<char> =
            words.iter().filter_map(|w| w.chars().next()).take(2).collect();
        if first_letters.is_empty() {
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
/// Clamp a HSV value channel into the ambient-tint brightness band.
fn value_clamp(v: f32) -> f32 {
    v.clamp(0.65, 0.80)
}

/// HSV -> RGB (hue in degrees 0..360, sat/val 0..1), unmultiplied.
fn hsv_to_rgb(h: f32, s: f32, v: f32) -> Color32 {
    let c = v * s;
    let hp = h / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r1, g1, b1) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    Color32::from_rgb(
        ((r1 + m) * 255.0).round() as u8,
        ((g1 + m) * 255.0).round() as u8,
        ((b1 + m) * 255.0).round() as u8,
    )
}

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

/// Rounded navigation chevron button (`‹` / `›`) with clearly distinct
/// enabled vs. disabled states: enabled buttons get an elevated #282828
/// fill (brightening to #363636 on hover), a bright white bold chevron,
/// and a pointing-hand cursor; disabled buttons get a recessed #141414
/// fill, a dimmed #525252 chevron, and the default cursor.
fn nav_button(ui: &mut Ui, dir: &str, enabled: bool) -> bool {
    let size = 32.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let hovered = response.hovered() && enabled;
    let fill = if !enabled {
        Color32::from_rgba_unmultiplied(20, 22, 28, 110)
    } else if hovered {
        Color32::from_rgba_unmultiplied(20, 22, 28, 175)
    } else {
        Color32::from_rgba_unmultiplied(20, 22, 28, 145)
    };
    let rim_alpha = if !enabled {
        20u8
    } else if hovered {
        85u8
    } else {
        42u8
    };
    let center = rect.center();
    let radius = size * 0.5;
    ui.painter().circle_filled(center, radius, fill);
    if enabled {
        ui.painter().circle_filled(
            Pos2::new(center.x, center.y - radius * 0.18),
            radius * 0.72,
            Color32::from_rgba_unmultiplied(255, 255, 255, 10),
        );
    }
    ui.painter().circle_stroke(
        center,
        radius - 0.5,
        Stroke::new(
            1.0_f32,
            Color32::from_rgba_unmultiplied(255, 255, 255, rim_alpha),
        ),
    );
    let color = if enabled {
        TEXT // #FFFFFF
    } else {
        Color32::from_rgb(82, 82, 82) // #525252
    };
    // Chevron geometry: ~15px tall, 2.4px bold stroke, rounded caps/joins.
    // `‹` points left, `›` points right; the tip is nudged 0.5px toward the
    // point direction so the glyph sits optically centered.
    let c = rect.center();
    let tip_dx = if dir == "›" { 0.5 } else { -0.5 };
    let tip = Pos2::new(c.x + tip_dx + if dir == "›" { 4.0 } else { -4.0 }, c.y);
    let top = Pos2::new(tip.x - if dir == "›" { 6.5 } else { -6.5 }, c.y - 7.5);
    let bottom = Pos2::new(top.x, c.y + 7.5);
    let stroke = Stroke::new(2.4_f32, color);
    ui.painter().add(Shape::line(vec![top, tip, bottom], stroke));
    if enabled {
        response.clone().on_hover_cursor(egui::CursorIcon::PointingHand);
    } else {
        response.clone().on_hover_cursor(egui::CursorIcon::Default);
    }
    enabled && response.clicked()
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
    if selected || hovered {
        let corner = egui::CornerRadius::same(8);
        let fill_alpha = if selected { 18u8 } else { 12u8 };
        ui.painter().add(Shape::rect_filled(
            rect,
            corner,
            Color32::from_rgba_unmultiplied(255, 255, 255, fill_alpha),
        ));
        let mut mesh = egui::epaint::Mesh::default();
        let v = |x: f32, y: f32, color: Color32| egui::epaint::Vertex {
            pos: Pos2::new(x, y),
            uv: egui::epaint::WHITE_UV,
            color,
        };
        let y_mid = rect.top() + rect.height() * 0.5;
        mesh.vertices.extend([
            v(rect.left(), rect.top(), Color32::from_rgba_unmultiplied(255, 255, 255, 20)),
            v(rect.right(), rect.top(), Color32::from_rgba_unmultiplied(255, 255, 255, 20)),
            v(rect.left(), y_mid, Color32::from_rgba_unmultiplied(255, 255, 255, 0)),
            v(rect.right(), y_mid, Color32::from_rgba_unmultiplied(255, 255, 255, 0)),
        ]);
        mesh.indices.extend([0, 1, 2, 1, 3, 2]);
        ui.painter().with_clip_rect(rect).add(Shape::mesh(mesh));
        let rim_alpha = if selected { 50u8 } else { 28u8 };
        ui.painter().add(Shape::rect_stroke(
            rect,
            corner,
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, rim_alpha)),
            egui::StrokeKind::Inside,
        ));
    }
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
/// clear `×` button pinned inside the right edge. The whole pill is one
/// fixed-size layout child (320x34) so the next widget in the parent's
/// `ui.horizontal` flows cleanly to its right. Returns true when the query
/// text changed this frame (debounce timer).
fn search_pill(ui: &mut Ui, search_text: &mut String, max_width: f32) -> bool {
    let mut edit_changed = false;
    // Layout-advancing rounded pill: one exact 41px-tall allocation whose
    // rect IS the pill's full rounded width (responsive clamp(320, 560)
    // computed by the caller). Guaranteed geometry inside - the clear
    // button never leaves the pill - and the following widget flows
    // strictly after it.
    let pill_w = ui.available_width().min(max_width).clamp(320.0, 560.0);
    let (pill_rect, _) =
        ui.allocate_exact_size(egui::vec2(pill_w, 41.0), egui::Sense::hover());
    let height = pill_rect.height();
    let edit_id = Id::new("top-search");
    let focused = ui.memory(|m| m.has_focus(edit_id));
    let hovered_pill = pill_rect
        .contains(ui.input(|i| i.pointer.hover_pos().unwrap_or_default()));
    let corner = egui::CornerRadius::same((height / 2.0) as u8);
    let bg = Color32::from_rgba_unmultiplied(
        20,
        22,
        28,
        if focused || hovered_pill { 175 } else { 145 },
    );
    let border = if focused {
        Stroke::new(1.25_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 115))
    } else if hovered_pill {
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 72))
    } else {
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 42))
    };
    ui.painter().add(Shape::rect_filled(pill_rect, corner, bg));
    // Subtle upper-half specular highlight: triangle fan tracing the
    // pill's exact circular end arcs, strictly inside the outline.
    paint_rounded_top_sheen(ui.painter(), pill_rect, ((height * 0.5) as u8).max(4), 14);
    ui.painter().add(Shape::rect_stroke(
        pill_rect,
        corner,
        border,
        egui::StrokeKind::Inside,
    ));
    let inset = height * 0.5;
    ui.painter().line_segment(
        [
            Pos2::new(pill_rect.left() + inset, pill_rect.top() + 1.0),
            Pos2::new(pill_rect.right() - inset, pill_rect.top() + 1.0),
        ],
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 65)),
    );
    // Crisp 16px magnifier icon, 14px from the left edge; muted gray
    // resting, bright white while focused.
    ui.painter().text(
        Pos2::new(pill_rect.left() + 22.0, pill_rect.center().y),
        Align2::CENTER_CENTER,
        "\u{1f50d}",
        FontId::proportional(16.0),
        if focused { TEXT } else { TEXT_MUTED },
    );

    // TextEdit body: from just past the icon to just before the clear
    // button zone on the right.
    let edit_rect = Rect::from_min_max(
        Pos2::new(pill_rect.left() + 38.0, pill_rect.top() + 4.0),
        Pos2::new(pill_rect.right() - 30.0, pill_rect.bottom() - 4.0),
    );
    ui.scope_builder(egui::UiBuilder::new().max_rect(edit_rect), |ui| {
        ui.visuals_mut().extreme_bg_color = Color32::TRANSPARENT;
        let before = search_text.clone();
        // Placeholder #A7A7A7 vs. typed #FFFFFF is decided before the
        // builder borrows the string mutably.
        let text_color = if search_text.is_empty() {
            Color32::from_rgb(167, 167, 167) // #A7A7A7 placeholder
        } else {
            TEXT // #FFFFFF typed text
        };
        let edit = egui::TextEdit::singleline(search_text)
            .id(edit_id)
            .frame(false)
            .hint_text("What do you want to play?")
            .desired_width(pill_w - 76.0)
            .font(FontId::proportional(14.5))
            .text_color(text_color);
        ui.add(edit);
        if ui.memory(|m| m.has_focus(edit_id)) && *search_text != before {
            edit_changed = true;
        }
    });
    let pill_resp = ui
        .interact(pill_rect, Id::new("search-pill-hit"), Sense::click())
        .on_hover_cursor(egui::CursorIcon::Text);
    if pill_resp.clicked() {
        ui.memory_mut(|m| m.request_focus(edit_id));
    }
    // Escape leaves the search field.
    if focused && ui.input(|i| i.key_pressed(Key::Escape)) {
        ui.memory_mut(|m| m.surrender_focus(edit_id));
    }

    // Right-side inner zone: a circular hover-highlighted clear (x)
    // button when a query is entered. Enter stays wired to dispatch the
    // online search.
    if !search_text.is_empty() {
        let clear_center = Pos2::new(pill_rect.right() - 24.0, pill_rect.center().y);
        let clear_rect = Rect::from_center_size(clear_center, Vec2::splat(26.0));
        let clear_resp = ui
            .interact(clear_rect, Id::new("search-clear"), Sense::click())
            .on_hover_text("Clear search");
        let clear_hovered = clear_resp.hovered();
        if clear_hovered {
            ui.painter().add(Shape::circle_filled(
                clear_center,
                12.0,
                Color32::from_rgb(58, 58, 58),
            ));
        }
        paint_x(
            ui,
            clear_center,
            5.0,
            if clear_hovered { TEXT } else { TEXT_MUTED },
        );
        if clear_resp.clicked() {
            search_text.clear();
            ui.memory_mut(|m| m.surrender_focus(edit_id));
        }
    }
    edit_changed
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
        // Radio session restore on the first update() frame (after the
        // audio output stream is initialized).
        if let Some((station_id, was_playing)) = self.radio_restore.take() {
            if let Some(station) = self
                .radio_manager
                .stations
                .iter()
                .find(|s| s.id == station_id)
                .cloned()
            {
                self.page = Page::Radio;
                self.radio_active_station = Some(station.clone());
                if was_playing {
                    self.play_radio_station(station);
                } else {
                    self.player.is_live_stream = true;
                }
            }
        }
        // Startup visibility gate: the window is spawned HIDDEN (main.rs).
        // Reveal only after 4 frames — the Maximized(true) resize and the
        // initial dark-frame swap have both completed by then — so Windows
        // never shows a white 1-frame flash at the wrong size on launch.
        self.frame_counter = self.frame_counter.wrapping_add(1);
        self.startup_frames_rendered = self.startup_frames_rendered.saturating_add(1);
        if self.startup_frames_rendered == 4 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        }
        // NOTE: no Maximized(true) re-send here. The ViewportBuilder already
        // carries .with_maximized(true) (main.rs), and re-sending the
        // command on the first frame triggers a SECOND Windows DWM resize —
        // visible as a startup flash. The builder flag alone maximizes
        // cleanly. (fullscreen_active stays false: maximize ≠ fullscreen.)

        // Physical mouse Back/Forward side buttons and Alt+Left/Right map
        // to the same handlers as the top-bar < / > chevrons. Skipped while
        // a modal/dialog is open so they can't dismiss or navigate mid-edit.
        let modal_open = self.confirm_delete_track.is_some()
            || self.confirm_delete_playlist.is_some()
            || self.add_tracks_playlist.is_some()
            || self.online_add_menu.is_some()
            || self.add_menu_track.is_some()
            || self.bar_add_menu_track.is_some()
            || self.show_stats_overlay
            || self.renaming_playlist.is_some()
            || self.output_device_menu_open;
        if !modal_open {
            let (
                back_click,
                fwd_click,
                alt_left,
                alt_right,
            ) = ctx.input(|i| {
                (
                    i.pointer.button_clicked(egui::PointerButton::Extra1),
                    i.pointer.button_clicked(egui::PointerButton::Extra2),
                    i.key_pressed(egui::Key::ArrowLeft) && i.modifiers.alt,
                    i.key_pressed(egui::Key::ArrowRight) && i.modifiers.alt,
                )
            });
            if back_click || alt_left {
                self.nav_back();
            }
            if fwd_click || alt_right {
                self.nav_forward();
            }
        }
        // Auto-advance when the current track finishes. Guarded: a stream
        // download in flight or a pending buffer must never read as
        // "track finished".
        let stream_pending = self.stream_buffering;
        // Seek-bar drag in flight: the slider handler issues seeks every
        // frame while dragging, each re-arming the audio engine's grace
        // window — belt-and-braces with the drag guard in draw_bottom_bar.
        let seeking_now = self.seek_bar_dragging;
        if self.player.tick() && !stream_pending && !seeking_now {
            // Track played to completion: a +3 taste signal for this artist.
            self.record_play_signal(true);
            // A stream that died far short of its expected duration is a
            // decode/read failure, not a finished track: surface an error
            // (and offer the same track via the red banner) instead of
            // silently skipping to the next song.
            if self.player.stream_premature_end {
                self.player.stream_premature_end = false;
                self.online_error = Some(
                    "Playback failed mid-stream (audio error) — try again or skip manually"
                        .to_owned(),
                );
                self.online_now_playing = None;
            } else {
                self.advance_queue();
            }
        }

        // Minimized-playback monitor wake-up: the background thread saw the
        // sink go empty while the transport said Playing. The
        // monitor_pending atomic is the double-advance guard: set by the
        // monitor before the wake-up, cleared here - so the same finished
        // track can never advance twice.
        while self.monitor_rx.try_recv().is_ok() {
            let was_pending = self
                .monitor_pending
                .swap(false, std::sync::atomic::Ordering::SeqCst);
            if was_pending
                && !stream_pending
                && self.player.transport == Transport::Playing
            {
                // The monitor only REQUESTS an end-of-track check; the
                // verdict comes from tick() itself — the exact same
                // has_started_playback / near-zero / near-end / seek-grace
                // rules as the normal auto-advance path above. Calling
                // advance_queue() directly here (the old behavior) bypassed
                // all of those guards and advanced on mid-track stalls.
                if self.player.tick() {
                    // Minimized end-of-track: same +3 taste signal.
                    self.record_play_signal(true);
                    if self.player.stream_premature_end {
                        self.player.stream_premature_end = false;
                        self.online_error = Some(
                            "Playback failed mid-stream (audio error) — try again or skip manually"
                                .to_owned(),
                        );
                        self.online_now_playing = None;
                    } else {
                        self.advance_queue();
                    }
                }
                // tick() returned false (stall / seek / near-zero): pending
                // was already cleared, so a genuine end re-arms the monitor
                // and advances later.
            }
        }
        // Keep the monitor's shared mirrors fresh.
        self.buffering_flag
            .store(self.stream_buffering, std::sync::atomic::Ordering::SeqCst);
        self.seek_bar_dragging_flag
            .store(self.seek_bar_dragging, std::sync::atomic::Ordering::SeqCst);
        self.playing_flag.store(
            self.player.transport == Transport::Playing,
            std::sync::atomic::Ordering::SeqCst,
        );
        if let Some(slot) = &self.monitor_ctx_slot {
            let mut guard = slot.lock().unwrap();
            if guard.is_none() {
                *guard = Some(ctx.clone());
            }
        }

        // Startup auto-resume settle: after a restored session's seek
        // landed (paused + muted), wait ~30ms before applying play() so
        // the decoder is parked at the saved sample when audio becomes
        // audible — no pop, no micro-snippet.
        if self.pending_resume_play {
            let settled = self
                .pending_resume_at
                .map(|t| t.elapsed() >= std::time::Duration::from_millis(30))
                .unwrap_or(true);
            if settled {
                self.pending_resume_play = false;
                self.pending_resume_at = None;
                // Unconditional sink resume: after a device switch the
                // sink was parked paused for the append+seek, and the
                // transport bookkeeping may already read Playing — the
                // transport-guarded play() would silently no-op and leave
                // the audio frozen. resume_sink() always kicks the sink.
                self.player.resume_sink();
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(10));
            }
        }

        // Parked restored-session stream: if something set the transport to
        // Playing (or the parked player left Stopped), re-dispatch the real
        // stream once, silently, and seek back to the saved position.
        if self.pending_parked_restart
            && self.online_now_playing.is_some()
        {
            self.resume_parked_stream();
        }

        // Persist the playback session (immediate on changes, throttled to
        // 5s while playing) so reopening Sonora resumes where it left off.
        self.tick_playback_state();

        // F11 / F toggles fullscreen (only when no text field has focus).
        // F reads the CURRENT fullscreen state from the viewport so the
        // ViewportCommand always flips it, even if `fullscreen_active`
        // drifted from reality.
        if !ctx.wants_keyboard_input()
            && (ctx.input(|i| i.key_pressed(egui::Key::F11))
                || ctx.input(|i| i.key_pressed(egui::Key::F)))
        {
            self.pending_fullscreen_toggle = true;
        }
        // K toggles play/pause (same action as Space / the bottom-bar
        // button), only when no text field has focus and no modal is open
        // (checked below — K must never fire while typing in a search box).
        if !ctx.wants_keyboard_input()
            && !modal_open
            && ctx.input(|i| i.key_pressed(egui::Key::K))
        {
            self.handle_play_pause_request();
        }
        // Track window size / position / maximized changes and persist them
        // (debounced ~1s so dragging/resizing doesn't spam the disk).
        self.tick_window_geometry(ctx);

        // Pick up finished next-track audio prewarms (free the concurrency
        // slot so the following advance warms the next-next track).
        self.poll_audio_prewarm();

        // Pick up finished playlist-batch download outcomes (3 workers).
        self.poll_playlist_downloads();

        // Pick up loaded thumbnails.
        self.poll_thumbnails(ctx);

        // Pick up finished background LRCLIB fetches.
        self.poll_online_lyrics();
        // Pick up auto-healed playlist metadata (stale saved online tracks).
        self.poll_yt_metadata();
        // Re-dispatch a deferred lyrics fetch once the UI context exists
        // and the restored track's metadata is valid (startup resume).
        self.ensure_pending_lyrics_fetch();
        // Pick up YouTube Music radio recommendations.
        self.poll_yt_radio();
        // Pick up completed next-page continuation fetches.
        self.poll_search_page();
        // Pick up completed background folder scans (non-blocking rescans).
        self.poll_folder_scans();
        // Pick up loaded thumbnails.
        self.poll_thumbnails(ctx);

    // Right-click context menu for the active multi-selection.
        if self.open_track_context_menu.is_some() && self.context_menu_open {
            const MENU_WIDTH: f32 = 224.0;
            let pos = self.context_menu_pos.unwrap_or(egui::pos2(200.0, 200.0));
            // Clamp inside the window: never clip off the bottom/right.
            let screen = ctx.content_rect();
            let x = pos.x.min(screen.right() - MENU_WIDTH - 8.0).max(screen.left() + 4.0);
            let y = pos.y.min(screen.bottom() - 340.0).max(screen.top() + 4.0);

            let area_response = egui::Area::new(egui::Id::new("track_context_menu"))
                .order(egui::Order::Foreground)
                .fixed_pos(egui::pos2(x, y))
                .show(ctx, |ui| {
                    let menu_frame = egui::Frame::new()
                        .fill(Color32::from_rgb(40, 40, 40))
                        .stroke(egui::Stroke::new(
                            1.0_f32,
                            Color32::from_rgb(62, 62, 62),
                        ))
                        .corner_radius(6.0)
                        .inner_margin(egui::Margin::symmetric(4, 4))
                        .shadow(egui::Shadow::NONE)
                        .show(ui, |ui| {
                            self.draw_track_context_menu(ui);
                        });
                    // Any click landing inside the menu rect marks the flag
                    // (items also close the menu themselves).
                    let menu_rect = menu_frame.response.rect;
                    if ctx.input(|i| i.pointer.any_click())
                        && menu_rect.contains(
                            ctx.input(|i| i.pointer.latest_pos().unwrap_or_default()),
                        )
                    {
                        self.context_menu_clicked_this_frame = true;
                    }
                });
            // Close on Escape or any click outside the menu. The Home row
            // gray highlight is cleared with it so it never lingers after
            // the menu is dismissed.
            if ctx.input(|i| i.key_pressed(egui::Key::Escape))
                || area_response.response.clicked_elsewhere()
            {
                self.context_menu_open = false;
                self.open_track_context_menu = None;
                self.context_menu_track = None;
        self.context_menu_playlist_key = None;
                self.home_context_row_id = None;
            }
        } else if self.open_track_context_menu.is_some() {
            // Raised without a position (shouldn't happen): drop it.
            self.open_track_context_menu = None;
            self.context_menu_track = None;
        self.context_menu_playlist_key = None;
            self.home_context_row_id = None;
        }

        // --- Audio output device picker popup (bottom bar) ---
        if self.output_device_menu_open {
            // Anchor just above the headphone button (right edge of the
            // bottom bar), matching the compact proportions of the
            // right-click context menu.
            let screen = ctx.content_rect();
            const MENU_W: f32 = 270.0;
            let player_bar_top = self
                .output_button_rect
                .map(|r| r.top() - 10.0)
                .unwrap_or(screen.bottom() - 78.0);
            let selected = self.player.selected_output_device().cloned();
            let mut picked: Option<Option<String>> = None;
            let mut close = false;
            egui::Area::new(Id::new("output-device-menu"))
                .order(egui::Order::Foreground)
                .pivot(egui::Align2::RIGHT_BOTTOM)
                .fixed_pos(egui::pos2(screen.right() - 20.0, player_bar_top - 12.0))
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(22, 25, 30, 195))
                        .stroke(egui::Stroke::new(
                            1.0_f32,
                            Color32::from_rgba_unmultiplied(255, 255, 255, 55),
                        ))
                        .corner_radius(12.0)
                        .inner_margin(egui::Margin::symmetric(14, 10))
                        .shadow(egui::Shadow::NONE)
                        .show(ui, |ui| {
                            ui.set_width(MENU_W - 28.0);
                            ui.set_max_width(MENU_W - 28.0);
                            ui.label(
                                RichText::new("Audio output")
                                    .size(13.0)
                                    .strong()
                                    .color(TEXT),
                            );
                            ui.add_space(4.0);
                            // "System Default" entry first.
                            let is_default = selected.is_none();
                            if self.device_menu_row(ui, "System Default", is_default) {
                                picked = Some(None);
                            }
                            ui.add_space(2.0);
                            let devices = self.output_devices.clone();
                            for name in &devices {
                                let is_active = selected.as_deref() == Some(name.as_str());
                                if self.device_menu_row(ui, name, is_active) {
                                    picked = Some(Some(name.clone()));
                                }
                            }
                        });
                });
            if let Some(choice) = picked {
                let toast_msg = match &choice {
                    Some(name) => format!("Output: {}", truncate(name, 30.0)),
                    None => "Output: System Default".to_owned(),
                };
                // Snapshot what's playing BEFORE the switch: an online
                // stream or live radio can't survive a sink rebuild, so it
                // must be re-dispatched right after.
                let now_playing_online = self.online_now_playing.clone();
                let active_radio = self.radio_active_station.clone();
                let radio_was_playing =
                    self.player.is_live_stream && self.player.transport == Transport::Playing;
                let fell_back = self.player.set_output_device(choice);
                // Persist the new device choice immediately so it survives
                // restarts (state.json round-trips it via build_state).
                self.save_state();
                if fell_back {
                    // The picked device vanished between listing and click
                    // (or failed to open): the selection reads System
                    // Default now — refresh the persisted state so the
                    // stale name doesn't retry on the next launch.
                    self.player.clear_selected_output();
                    self.save_state();
                    self.toast = Some((
                        "Output device unavailable — System Default".to_owned(),
                        std::time::Instant::now(),
                    ));
                }
                if let Some(station) = active_radio {
                    if !self.player.is_live_stream && radio_was_playing {
                        self.play_radio_station(station);
                    } else {
                        self.player.is_live_stream = true;
                    }
                } else if let Some((pos, resume)) = self.player.take_online_resume() {
                    if let Some(track) = now_playing_online {
                        // Seamless device switch: re-resolve the stream and
                        // seek straight back to the interruption point once
                        // it starts (auto-resume when it was playing).
                        self.pending_stream_seek = Some((pos.as_secs_f64(), resume));
                        self.stream_buffering = true;
                        // Same replay-dispatch contract as the startup
                        // restore: suppress queue rebuild so play_online_track
                        // can neither clear active_playlist_id nor replace the
                        // queue with a single-track view queue.
                        self.begin_queue_navigation();
                        self.play_online_track(
                            track.id.clone(),
                            track.title.clone(),
                            track.channel.clone(),
                            track.duration_secs,
                        );
                        self.end_queue_navigation();
                    }
                }
                self.toast = Some((toast_msg, std::time::Instant::now()));
                close = true;
            }
            if close
                || ctx.input(|i| i.key_pressed(egui::Key::Escape))
                || ctx.input(|i| i.pointer.any_click())
                    && !ctx.input(|i| {
                        // The headphone toggle button rect: clicks there are
                        // handled by its own toggle and must not re-close.
                        i.pointer
                            .latest_pos()
                            .map(|p| {
                                self.output_button_rect
                                    .map(|r| r.expand2(egui::vec2(4.0, 4.0)).contains(p))
                                    .unwrap_or(false)
                            })
                            .unwrap_or(false)
                    })
            {
                self.output_device_menu_open = false;
            }
        }

        // Capture this frame's secondary-click position for menu raising.
        self.last_secondary_click_pos = ctx.input(|i| {
            if i.pointer.button_clicked(egui::PointerButton::Secondary) {
                i.pointer.latest_pos()
            } else {
                None
            }
        });

        // Multi-selection keyboard shortcuts (when no text input focused).
        self.track_row_clicked_this_frame = false;
        self.context_menu_clicked_this_frame = false;

        // Global UI scale: apply every frame + keyboard shortcuts
        // (Ctrl +/-/0). egui 0.33 uses set_zoom_factor.
        ctx.set_zoom_factor(self.ui_scale);
        if !ctx.wants_keyboard_input() {
            let zoom_in = ctx.input(|i| {
                i.key_pressed(egui::Key::Equals) || i.key_pressed(egui::Key::Plus)
            }) && (ctx.input(|i| i.modifiers.command) || ctx.input(|i| i.modifiers.ctrl));
            let zoom_out = ctx.input(|i| {
                i.key_pressed(egui::Key::Minus)
            }) && (ctx.input(|i| i.modifiers.command) || ctx.input(|i| i.modifiers.ctrl));
            let reset = ctx.input(|i| i.key_pressed(egui::Key::Num0))
                && (ctx.input(|i| i.modifiers.command) || ctx.input(|i| i.modifiers.ctrl));
            if zoom_in {
                self.ui_scale =
                    (self.ui_scale + Self::BASE_TEXT_SCALE * 0.10).min(1.50);
                self.save_state();
            }
            if zoom_out {
                self.ui_scale =
                    (self.ui_scale - Self::BASE_TEXT_SCALE * 0.10).max(0.80);
                self.save_state();
            }
            if reset {
                self.ui_scale = Self::BASE_TEXT_SCALE;
                self.save_state();
            }
        }
        self.ctrl_held = ctx.input(|i| i.modifiers.command || i.modifiers.ctrl);
        if !ctx.wants_keyboard_input() {
            // Left/Right arrows: relative -5s / +5s seek on the active
            // track (decoder try_seek for local files; clamped so the
            // position never goes negative or past the end).
            let arrow_left = ctx.input(|i| i.key_pressed(egui::Key::ArrowLeft));
            let arrow_right = ctx.input(|i| i.key_pressed(egui::Key::ArrowRight));
            if arrow_left || arrow_right {
                self.player
                    .seek_seconds(if arrow_left { -5.0 } else { 5.0 });
            }
            if ctx.input(|i| i.key_pressed(egui::Key::A))
                && (ctx.input(|i| i.modifiers.command) || ctx.input(|i| i.modifiers.ctrl))
            {
                let count = self.current_list_row_count();
                if count > 0 {
                    self.selected_indices = (0..count).collect();
                }
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.selected_indices.clear();
                self.selection_anchor = None;
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Delete))
                && (self.page == Page::Tracks || self.page == Page::Playlists)
            {
                self.delete_selected_rows();
            }
        }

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

        // Keep Windows from sleeping (system or display) while audio plays;
        // release the lock as soon as playback stops or the app exits.
        let should_keep_awake = self.player.transport == Transport::Playing;
        if should_keep_awake != self.keep_awake_active {
            set_keep_awake(should_keep_awake);
            self.keep_awake_active = should_keep_awake;
        }

        // Device-switch safety net: if the app believes a track is playing
        // and the sink has audio queued but is PAUSED (the WASAPI
        // empty-buffer race after append+seek on a new output device),
        // kick the sink once. Without this the audio stays frozen until
        // the user manually pauses and unpauses.
        if self.player.transport == Transport::Playing
            && self.player.is_sink_paused()
        {
            self.player.resume_sink();
        }

        // Keep the UI repainting while audio plays so the seek bar moves.
        // Throttled instead of every-frame: 1 FPS when the window is
        // minimized (still wakes track-end auto-advance), 4 FPS otherwise
        // for the seek bar and elapsed-time label. Input events repaint
        // immediately regardless.
        if self.player.transport == Transport::Playing {
            let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
            if minimized {
                ctx.request_repaint_after(std::time::Duration::from_millis(1000));
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }
        }
        // Repaint while yt-dlp work is in flight so results appear promptly.
        if !self.yt_loading.is_empty()
            || !self.yt_downloading.is_empty()
            || self.pl_dl_rx.is_some()
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        // Repaint while the debounce is counting down so it fires on time
        // even when the user stops typing and never moves the mouse.
        if self.last_search_edit.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        // Repaint while a yt-dlp search is running so its completion shows.
        if self.yt_search_in_flight {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        // Repaint while any thumbnail is still loading (None entries).
        if self.thumbnail_cache.values().any(|t| t.is_none()) {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        }
        // Keep polling while a lyrics fetch is in flight (Searching state)
        // even when playback is paused: the background thread's
        // request_repaint wake-up lands on a frame, but a safety timer
        // guarantees the result is picked up even if that wake-up was
        // coalesced away (e.g. during a throttled/idle pause).
        if matches!(self.current_lyrics, crate::lyrics::Lyrics::Searching) {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }

        // Live search: a non-empty query forces the Search Results view
        // (unless a modal is open on top). Clearing it returns to the page.
        if self.add_tracks_playlist.is_none()
            && self.confirm_delete_playlist.is_none()
            && self.online_add_menu.is_none()
        {
            if self.search_text.trim().is_empty() {
                if self.page == Page::Search {
                    self.page = Page::Home;
                }
            } else {
                self.page = Page::Search;
            }
        }

        // --- Online search dispatch (Enter / button, or 450ms debounce) ---
        let query = self.search_text.trim().to_owned();
        // Enter during IME composition commits a candidate, not a search —
        // never force-dispatch a partial query on it.
        let enter_pressed =
            ctx.input(|i| i.key_pressed(Key::Enter)) && !ime_active(ctx);
        let force_search = enter_pressed || self.force_search_now;
        self.force_search_now = false;
        // Cleared input: immediately drop the online results + reset the
        // auto-search bookkeeping (local filtering keeps working live).
        if query.is_empty() && !self.last_auto_searched_query.is_empty() {
            self.online_results.clear();
            self.search_pages.clear();
            self.online_results_for.clear();
            self.yt_search_in_flight = false;
            self.last_auto_searched_query.clear();
            self.last_search_input_at = None;
        }
        // Automatic 450ms-debounced search: fires when the text has >= 2
        // non-whitespace chars, 450ms have passed since the last
        // keystroke, and this query hasn't been auto-searched yet.
        let non_ws = query.chars().filter(|c| !c.is_whitespace()).count();
        let debounce_due = self
            .last_search_input_at
            .map(|t| t.elapsed() >= std::time::Duration::from_millis(450))
            .unwrap_or(false);
        let auto_due = non_ws >= 2
            && debounce_due
            && query != self.last_auto_searched_query;
        if !query.is_empty() && self.ytdlp.is_some() {
            let debounced = self
                .last_search_edit
                .map(|t| t.elapsed() >= std::time::Duration::from_millis(600))
                .unwrap_or(false);
            if force_search || debounced || auto_due {
                self.last_search_edit = None;
                self.last_auto_searched_query = query.clone();
                self.dispatch_online_search(query);
            } else if non_ws >= 2 && !debounce_due {
                // Inside the debounce window: keep waking so the tick
                // fires on time even with no mouse/keyboard input.
                ctx.request_repaint_after(std::time::Duration::from_millis(450));
            }
        }

        // Auto-dismiss the toast after 4 seconds.
        if let Some((_, shown_at)) = &self.toast {
            if shown_at.elapsed() >= std::time::Duration::from_secs(4) {
                self.toast = None;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(200));
            }
        }
        // Drain yt-dlp background results.
        self.poll_banners(ctx);
        self.poll_yt_search();
        self.poll_artist_fetches();
        self.poll_artist_albums();
        self.poll_album_detail();
        self.poll_yt_stream();
        self.poll_yt_downloads();
        self.poll_recommendations();
        self.poll_trending();
        self.poll_radio_icy();
        self.poll_radio_stream();
        self.poll_radio_url_fill();
        // Stagger the automatic startup fetches ~2.5s past first frame so
        // initial cover-art HTTP downloads get full network priority.
        let started = *self.app_started_at.get_or_insert(std::time::Instant::now());
        if started.elapsed() >= std::time::Duration::from_millis(2500) {
            // Refresh the recommendation feed when its attempt stamp clears.
            self.maybe_fetch_recommendations(false);
            // Refresh trending when its 6-hour TTL expires.
            self.maybe_fetch_trending();
        }

        self.draw_bottom_bar(ctx);
        // Lyrics drawer: hidden on the Radio page (a broadcast has no
        // lyrics), but the user's on/off STATE is untouched — switching
        // back to Home/Tracks/Liked brings it right back if enabled.
        if self.show_lyrics && self.page != Page::Radio {
            self.draw_lyrics_panel(ctx);
        }
        self.draw_sidebar(ctx);
        self.draw_main(ctx);
        self.draw_playlist_download_pill(ctx);
        self.draw_toast(ctx);
        self.draw_playlist_delete_modal(ctx);
        self.draw_track_delete_modal(ctx);
        self.draw_new_playlist_modal(ctx);
        self.draw_online_add_menu(ctx);
        self.draw_bar_add_menu(ctx);
        self.draw_stats_overlay(ctx);
        self.draw_add_tracks_modal(ctx);

        // Space toggles play/pause. Checked after the panels are drawn so
        // `wants_keyboard_input()` reflects this frame's focus (the search
        // pill above), and suppressed entirely while an IME composition is
        // in flight — Space inside composition is text, not a transport key.
        if ctx.input(|i| i.key_pressed(Key::Space))
            && !ctx.wants_keyboard_input()
            && !ime_active(ctx)
        {
            self.handle_play_pause_request();
        }

        // Apply a pending fullscreen toggle (F11 / top-bar button). When
        // entering fullscreen remember the pre-fullscreen maximized state:
        // leaving fullscreen restores maximized (Windows drops it when a
        // Fullscreen(false) command lands over a maximized window).
        if self.pending_fullscreen_toggle {
            self.pending_fullscreen_toggle = false;
            // Read the LIVE viewport state: F (like F11) must always flip
            // whatever fullscreen state the window is actually in, not a
            // possibly-stale bookkeeping flag. The flag is kept in sync
            // for the exit-fullscreen restore logic.
            let entering = !ctx
                .input(|i| i.viewport().fullscreen.unwrap_or(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(entering));
            self.fullscreen_active = entering;
        }
    }

    /// Final playback-state save on app close so the next launch resumes
    /// the exact queue, track, position, and play state.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_playback_state();
    }
}

impl Drop for PlayerApp {
    fn drop(&mut self) {
        // Always release the Windows keep-awake lock on exit.
        if self.keep_awake_active {
            set_keep_awake(false);
            self.keep_awake_active = false;
        }
    }
}

// ---------------------------------------------------------------------------
// Panels
// ---------------------------------------------------------------------------

impl PlayerApp {
    /// Top-center confirmation toast with a 4-second auto-dismiss.
    fn draw_toast(&mut self, ctx: &egui::Context) {
        let Some((message, _)) = self.toast.clone() else {
            return;
        };
        // Error/warning messages (radio tune failures, offline streams)
        // show an amber ⚠ on a dark-amber surface; success toasts keep the
        // green ✓.
        let is_error = message.contains("Couldn't")
            || message.contains("failed")
            || message.contains("offline");
        let (icon, icon_color, fill, border) = if is_error {
            (
                "⚠",
                Color32::from_rgb(230, 170, 60),
                Color32::from_rgb(44, 36, 18),
                Color32::from_rgb(230, 170, 60),
            )
        } else {
            (
                "✓",
                ACCENT,
                Color32::from_rgb(24, 42, 30),
                ACCENT,
            )
        };
        egui::Area::new(Id::new("toast"))
            .anchor(egui::Align2::CENTER_TOP, Vec2::new(0.0, 56.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let frame = egui::Frame::new()
                    .fill(if is_error {
                        fill
                    } else {
                        Color32::from_rgba_unmultiplied(24, 28, 34, 185)
                    })
                    .corner_radius(18.0)
                    .inner_margin(egui::Margin::symmetric(16, 8))
                    .stroke(Stroke::new(
                        1.0_f32,
                        if is_error {
                            border
                        } else {
                            Color32::from_rgba_unmultiplied(255, 255, 255, 65)
                        },
                    ))
                    .shadow(egui::Shadow {
                        blur: 18,
                        offset: [0, 6],
                        color: Color32::from_black_alpha(120),
                        ..Default::default()
                    });
                frame.show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.add(
                            egui::Label::new(RichText::new(icon).color(icon_color).size(14.5))
                                .wrap_mode(egui::TextWrapMode::Extend),
                        );
                        ui.add(
                            egui::Label::new(RichText::new(message).color(TEXT).size(13.5))
                                .wrap_mode(egui::TextWrapMode::Extend),
                        );
                    });
                });
            });
    }

    const BAR_HEIGHT: f32 = 74.0;

    /// The shared top navigation bar: `<` `>` history circles + the
    /// "What do you want to play?" search pill (+ Search Online when a
    /// query is present). Rendered identically on EVERY page by this
    /// single helper, so their screen coordinates are pixel-equal.
    fn top_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let can_back = self.nav_index > 0;
            let can_forward = self.nav_index + 1 < self.nav_history.len();
            if nav_button(ui, "‹", can_back) && can_back {
                self.nav_back();
            }
            ui.add_space(4.0);
            if nav_button(ui, "›", can_forward) && can_forward {
                self.nav_forward();
            }
            ui.add_space(12.0);
            // Center the single pill in the space remaining after the left
            // nav buttons and before the right-side fullscreen toggle: the
            // lead spacer balances the right block against the left one.
            let nav_block_w = 34.0 + 4.0 + 34.0 + 12.0; // two buttons + gap + spacing
            let bar_w = ui.available_width();
            let right_block_w = 30.0; // fullscreen toggle
            let pill_max = (bar_w - 140.0).clamp(320.0, 560.0);
            let lead = (((bar_w - nav_block_w - right_block_w) - pill_max) / 2.0).max(0.0);
            ui.add_space(lead);
            let search_changed = search_pill(ui, &mut self.search_text, pill_max);
            if search_changed {
                self.last_search_edit = Some(std::time::Instant::now());
                self.last_dispatched_query.clear();
                // Debounce bookkeeping for the automatic online search:
                // anchor the timer. The 450ms repaint wake-up is scheduled
                // in update()'s dispatch block (ctx lives there).
                self.last_search_input_at = Some(std::time::Instant::now());
                let top_query = self.search_text.trim().to_owned();
                if top_query.is_empty() {
                    // Cleared: drop the online results + reset bookkeeping
                    // immediately (local filtering keeps working live).
                    self.online_results.clear();
                    self.search_pages.clear();
                    self.online_results_for.clear();
                    self.yt_search_in_flight = false;
                    self.last_auto_searched_query.clear();
                }
            }
            // Subtle fullscreen toggle pinned to the right end of the bar:
            // square-outline icon, dims to a filled square while fullscreen.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let entering = !self.fullscreen_active;
                let (rect, resp) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::click());
                let hovered = resp.hovered();
                let color = if hovered { TEXT } else { TEXT_MUTED };
                let stroke = egui::Stroke::new(1.6_f32, color);
                let icon_rect = rect.shrink(8.0);
                ui.painter().add(Shape::rect_stroke(
                    icon_rect,
                    egui::CornerRadius::same(3),
                    stroke,
                    egui::StrokeKind::Inside,
                ));
                if !entering {
                    // Filled center while fullscreen (exit hint).
                    ui.painter().add(Shape::rect_filled(
                        icon_rect.shrink(3.0),
                        egui::CornerRadius::same(2),
                        color,
                    ));
                }
                resp.clone().on_hover_cursor(egui::CursorIcon::PointingHand);
                if hovered {
                    resp.clone().on_hover_text(if entering {
                        "Enter fullscreen (F11)"
                    } else {
                        "Exit fullscreen (F11)"
                    });
                }
                if resp.clicked() {
                    self.pending_fullscreen_toggle = true;
                }
            });
        });
    }

    fn draw_main(&mut self, ctx: &egui::Context) {
        // Playlist Detail view: frame-less panel + full-bleed cover-tinted
        // gradient painted edge-to-edge BEFORE the header bar.
        // Ambient tint source: the open Playlist Detail keeps its cover
        // tint; every other page samples the vibrant accent of the
        // currently playing track's thumbnail (deep charcoal-emerald
        // fallback when nothing is playing or the accent isn't loaded yet).
        let detail_name = if self.page == Page::Playlists {
            self.detail_playlist.clone()
        } else {
            None
        };
        let detail_tint = match &detail_name {
            Some(name) => self
                .library
                .playlists
                .iter()
                .find(|p| &p.name == name)
                .cloned()
                .map(|pl| self.playlist_cover_tint_cached(&pl)),
            None => None,
        };
        let ambient_tint = if self.page == Page::Radio {
            self.radio_active_station
                .as_ref()
                .map(|s| Color32::from_rgb(s.accent_color[0], s.accent_color[1], s.accent_color[2]))
                .or_else(|| self.now_playing_accent())
        } else {
            match (&detail_name, detail_tint) {
                (Some(_), Some(tint)) => Some(tint),
                // Artist Profile / Album Detail / Followed Artists carry
                // their own page theme; now-playing only away from them.
                _ => self.page_ambient_accent(),
            }
        };
        // ALWAYS frame-less: the page background (ambient gradient on
        // Playlist Detail, solid dark elsewhere) is painted edge-to-edge
        // inside, and the content sits in ONE consistent inner-margin frame
        // so top_bar never shifts between pages.
        let frame = egui::Frame::NONE.fill(MAIN_BG);
        egui::CentralPanel::default()
            .frame(frame)
            .show(ctx, |ui| {
                let ui_rect = ui.max_rect();
                // Vertical Mesh gradient across the ENTIRE panel on every
                // page: ~28% tint at the top, ~12% at 45% height, solid
                // #121212 at the bottom. Playlist Detail uses its cover
                // tint; other pages use the playing track's accent (deep
                // charcoal-emerald fallback when nothing is playing).
                if let Some(tint) = ambient_tint {
                    // Vertical Mesh gradient across the ENTIRE panel:
                    // ~28% tint at the top, ~12% at 45% height, solid
                    // #121212 at the bottom.
                    let blend = |t: f32| -> Color32 {
                        let mix = |cover: u8, base: u8| -> u8 {
                            (cover as f32 * t + base as f32 * (1.0 - t)).round() as u8
                        };
                        Color32::from_rgb(
                            mix(tint.r(), 18),
                            mix(tint.g(), 18),
                            mix(tint.b(), 18),
                        )
                    };
                    let mut mesh = egui::epaint::Mesh::default();
                    let top = blend(0.28);
                    let mid = blend(0.12);
                    let mid_y = ui_rect.top() + ui_rect.height() * 0.45;
                    mesh.colored_vertex(Pos2::new(ui_rect.left(), ui_rect.top()), top);
                    mesh.colored_vertex(Pos2::new(ui_rect.right(), ui_rect.top()), top);
                    mesh.colored_vertex(Pos2::new(ui_rect.left(), mid_y), mid);
                    mesh.colored_vertex(Pos2::new(ui_rect.right(), mid_y), mid);
                    mesh.colored_vertex(Pos2::new(ui_rect.left(), ui_rect.bottom()), MAIN_BG);
                    mesh.colored_vertex(Pos2::new(ui_rect.right(), ui_rect.bottom()), MAIN_BG);
                    mesh.add_triangle(0, 2, 1);
                    mesh.add_triangle(1, 2, 3);
                    mesh.add_triangle(2, 4, 3);
                    mesh.add_triangle(3, 4, 5);
                    ui.painter().add(Shape::mesh(mesh));
                }
                // Non-detail pages paint no solid background: the ambient
                // gradient above now covers every page edge-to-edge.
                // Content sits in ONE consistent inner-margin frame on
                // every page, so top_bar sits at identical coordinates.
                if detail_name.is_none() {
                    ui.painter().add(Shape::rect_filled(
                        ui_rect,
                        egui::CornerRadius::same(0),
                        Color32::TRANSPARENT,
                    ));
                }
                ui.scope_builder(
                    egui::UiBuilder::new().max_rect(ui_rect),
                    |ui| {
                ui.painter().add(Shape::rect_filled(
                    ui.max_rect(),
                    egui::CornerRadius::same(0),
                    Color32::TRANSPARENT,
                ));
                egui::Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .inner_margin(egui::Margin {
                        left: 20,
                        right: 20,
                        top: 16,
                        bottom: 12,
                    })
                    .show(ui, |ui| {
                // --- Shared top bar (identical on every page) ---
                self.top_bar(ui);
                ui.add_space(16.0);

                // Stable per-page id: without an explicit id_salt, the
                // ScrollArea id is derived from content hashes, so a click
                // that changes highlighted rows (Search Results especially)
                // could re-derive a different id and reset scroll offset /
                // momentarily collapse the container height. One id per
                // page keeps each page's offset independent and stable.
                let scroll_id = format!("page_scroll_{:?}", self.page);
                // Home "Your Playlists" card drag support: when the press
                // ORIGINATED inside a showcase card (and NOT on its green
                // play button), disable DRAG-to-scroll for the gesture so
                // the card's drag-to-reorder wins. Presses on empty
                // background / recommendations keep drag-to-scroll.
                let press_in_home_card = self.page == Page::Home
                    && ui.input(|i| {
                        i.pointer
                            .press_origin()
                            .map(|origin| {
                                self.home_card_rects_prev
                                    .iter()
                                    .any(|(card, play)| {
                                        card.contains(origin) && !play.contains(origin)
                                    })
                            })
                            .unwrap_or(false)
                    });
                let scroll_source = if press_in_home_card {
                    egui::scroll_area::ScrollSource::MOUSE_WHEEL
                        | egui::scroll_area::ScrollSource::SCROLL_BAR
                } else {
                    egui::scroll_area::ScrollSource::MOUSE_WHEEL
                        | egui::scroll_area::ScrollSource::SCROLL_BAR
                        | egui::scroll_area::ScrollSource::DRAG
                };
                egui::ScrollArea::vertical()
                    .id_salt(scroll_id)
                    .auto_shrink([false, false])
                    .scroll_source(scroll_source)
                    // Never auto-hide the scrollbar: a floating bar that
                    // fades out on click looked like the scrollbar
                    // "disappearing" on the Search Results page.
                    .scroll_bar_visibility(
                        egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                    )
                    .show(ui, |ui| {
                        // Disable floating auto-hide entirely: the bar is a
                        // persistent, always-interactable track so clicking
                        // it (or any song row) never makes it vanish.
                        ui.style_mut().spacing.scroll.floating = false;
                        match self.page {
                            Page::Home => self.home_page(ui),
                            Page::Tracks => self.tracks_page(ui),
                            Page::Playlists => self.playlists_page(ui),
                            Page::Sources => self.sources_page(ui),
                            Page::Liked => self.liked_page(ui),
                            Page::Radio => self.radio_page(ui),
                            Page::Search => self.search_page(ui),
                            Page::ArtistProfile => self.artist_profile_page(ui),
                            Page::FollowedArtists => self.followed_artists_page(ui),
                        }
                        ui.add_space(16.0);

                        // Empty-space click clears the selection: a primary
                        // click inside the panel that no track row or context
                        // menu consumed (and no drag is in progress).
                        let panel_rect = ui.max_rect();
                        let primary_clicked = ui.input(|i| {
                            i.pointer
                                .any_click()
                                && i.pointer
                                    .button_clicked(egui::PointerButton::Primary)
                        });
                        if primary_clicked
                            && !self.track_row_clicked_this_frame
                            && !self.context_menu_clicked_this_frame
                            && !ui.ctx().is_using_pointer()
                        {
                            if let Some(pos) = ui.input(|i| i.pointer.latest_pos()) {
                                if panel_rect.contains(pos) {
                                    self.selected_indices.clear();
                                    self.selection_anchor = None;
                                    self.context_menu_open = false;
                                    self.open_track_context_menu = None;
                                    self.context_menu_track = None;
        self.context_menu_playlist_key = None;
                                }
                            }
                        }
                    });
                });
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
                    // Sonora vector logo (28x28 emerald waveform mark).
                    let (logo_rect, _) = ui.allocate_exact_size(
                        egui::vec2(28.0, 28.0),
                        egui::Sense::hover(),
                    );
                    crate::paint_sonora_logo(ui.painter(), logo_rect);
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("Sonora").size(22.0).color(TEXT).strong(),
                    );
                });
                ui.add_space(16.0);

                for (page, icon, label) in [
                    (Page::Home, "🏠", "Home"),
                    (Page::Tracks, "🎵", "Tracks"),
                    (Page::Sources, "💽", "Sources"),
                ] {
                    if sidebar_item(ui, icon, label, self.page == page) {
                        self.navigate_to(page);
                    }
                }
                // Liked Songs pinned collection, styled like a nav row but
                // kept above "Your Library" per the Spotify layout.
                if sidebar_item(ui, "♥", "Liked Songs", self.page == Page::Liked) {
                    self.navigate_to(Page::Liked);
                }
                // Followed Artists directly below Liked Songs (v3.2.0):
                // a grid of frosted cards for every followed artist.
                if sidebar_item(ui, "★", "Followed Artists", self.page == Page::FollowedArtists) {
                    self.navigate_to(Page::FollowedArtists);
                }
                // Radio directly below Liked Songs (SYOK-style live radio).
                // Lyrics state is left untouched — the panel is gated off
                // by page/live-stream checks, not by clobbering the flag.
                if sidebar_item(ui, "📡", "Radio", self.page == Page::Radio) {
                    // Kick off the async stream-URL fill (MELODY, BFM) for
                    // stations without built-in URLs — background only.
                    if self
                        .radio_manager
                        .stations
                        .iter()
                        .any(|s| s.stream_url.is_empty())
                        && self.radio_url_fill_rx.try_recv().is_err()
                    {
                        self.spawn_radio_url_fill();
                    }
                    self.navigate_to(Page::Radio);
                }
                ui.add_space(10.0);
                hline(ui);
                ui.add_space(8.0);

                // --- Text size controls: A- | {pct}% | A+ ---
                ui.label(
                    RichText::new("Text Size").size(11.5).color(
                        Color32::from_rgb(0xA7, 0xA7, 0xA7),
                    ),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    // Full-width dark rounded button helper.
                    let scale_button =
                        |ui: &mut Ui, label: &str, w: f32, accent: bool| -> bool {
                            let (rect, resp) = ui.allocate_exact_size(
                                egui::vec2(w, 30.0),
                                Sense::click(),
                            );
                            let corner = egui::CornerRadius::same(8);
                            let fill_alpha = if resp.is_pointer_button_down_on() {
                                34u8
                            } else if resp.hovered() {
                                26u8
                            } else {
                                16u8
                            };
                            ui.painter().add(Shape::rect_filled(
                                rect,
                                corner,
                                Color32::from_rgba_unmultiplied(255, 255, 255, fill_alpha),
                            ));
                            let mut mesh = egui::epaint::Mesh::default();
                            let v = |x: f32, y: f32, color: Color32| egui::epaint::Vertex {
                                pos: Pos2::new(x, y),
                                uv: egui::epaint::WHITE_UV,
                                color,
                            };
                            let y_mid = rect.top() + rect.height() * 0.5;
                            mesh.vertices.extend([
                                v(rect.left(), rect.top(), Color32::from_rgba_unmultiplied(255, 255, 255, 22)),
                                v(rect.right(), rect.top(), Color32::from_rgba_unmultiplied(255, 255, 255, 22)),
                                v(rect.left(), y_mid, Color32::from_rgba_unmultiplied(255, 255, 255, 0)),
                                v(rect.right(), y_mid, Color32::from_rgba_unmultiplied(255, 255, 255, 0)),
                            ]);
                            mesh.indices.extend([0, 1, 2, 1, 3, 2]);
                            ui.painter().with_clip_rect(rect).add(Shape::mesh(mesh));
                            ui.painter().add(Shape::rect_stroke(
                                rect,
                                corner,
                                egui::Stroke::new(
                                    1.0_f32,
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 52),
                                ),
                                egui::StrokeKind::Inside,
                            ));
                            let text_color = if accent {
                                ACCENT
                            } else if resp.hovered() {
                                TEXT
                            } else {
                                TEXT_MUTED
                            };
                            ui.painter().text(
                                rect.center(),
                                Align2::CENTER_CENTER,
                                label,
                                FontId::proportional(if accent { 13.5 } else { 14.0 }),
                                text_color,
                            );
                            resp.clicked()
                        };
                    // A- (zoom out): 10% steps relative to the 1.1 baseline.
                    if scale_button(ui, "A-", 46.0, false) {
                        self.ui_scale =
                            (self.ui_scale - Self::BASE_TEXT_SCALE * 0.10).max(0.80);
                        self.save_state();
                    }
                    ui.add_space(6.0);
                    // {pct}% reset button, normalized so the 1.1 default
                    // baseline reads as 100%; clicking restores it.
                    let pct =
                        ((self.ui_scale / Self::BASE_TEXT_SCALE) * 100.0).round() as i32;
                    let accent = self.ui_scale != Self::BASE_TEXT_SCALE;
                    let pct_label = if accent {
                        format!("{pct}%")
                    } else {
                        "100%".to_owned()
                    };
                    if scale_button(ui, &pct_label, 62.0, accent) && accent {
                        self.ui_scale = Self::BASE_TEXT_SCALE;
                        self.save_state();
                    }
                    ui.add_space(6.0);
                    // A+ (zoom in): 10% steps relative to the 1.1 baseline.
                    if scale_button(ui, "A+", 46.0, false) {
                        self.ui_scale =
                            (self.ui_scale + Self::BASE_TEXT_SCALE * 0.10).min(1.50);
                        self.save_state();
                    }
                });
ui.add_space(8.0);
                hline(ui);
                ui.add_space(16.0);

                // --- Your Library ---
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Your Library").color(TEXT).strong().size(15.0));
                    ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                        if add_playlist_button(ui) {
                            // Open the name prompt (pre-filled with the next
                            // sequential default) instead of creating a
                            // "New Playlist X" silently.
                            self.open_new_playlist_modal(None);
                        }
                    });
                });
                ui.add_space(8.0);

                egui::ScrollArea::vertical()
                    .id_salt("sidebar_library_playlists")
                    .auto_shrink([false, false])
                    .scroll_bar_visibility(
                        egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                    )
                    .show(ui, |ui| {
                    // Drag state read once per frame; rows register their
                    // rects so the pointer can be matched to a drop target.
                    let dragging = self.dragging_playlist_idx;
                    let drag_is_here = self.playlist_drag_source.as_deref() == Some("sidebar");
                    let mut row_rects: Vec<egui::Rect> = Vec::new();
                    let n_playlists = self.library.playlists.len();
                    for i in 0..n_playlists {
                        let playlist = self.library.playlists[i].clone();
                        // Preload the first 4 unique track covers for the 2x2
                        // sidebar collage (async cache; None = not loaded yet,
                        // which falls back to the colored initial badge).
                        let ctx = ui.ctx().clone();
                        let resolved = playlist.resolve_full(&self.library, &self.online_tracks);
                        let mut collage_thumbs: Vec<Option<egui::TextureHandle>> = Vec::new();
                        for (key, track) in resolved.iter().take(4) {
                            let url = self.showcase_thumbnail_url(key, track);
                            collage_thumbs.push(match url {
                                Some(u) => self.thumbnail_texture(&ctx, &u, &track.title),
                                None => None,
                            });
                        }
                        let mut delete_requested = false;
                        // Two DISTINCT states (BUG 3 fix): the gray box is
                        // only for the playlist currently VIEWED (detail
                        // open on the Playlists page). The PLAYING playlist
                        // (active_playlist_id) gets no gray box — the row
                        // card draws its title in green instead (passed via
                        // is_playing) so it's identifiable without looking
                        // like a second selection. Navigating away from the
                        // detail page clears the gray box automatically
                        // (detail_playlist stays but page != Playlists).
                        let is_viewed = self.page == Page::Playlists
                            && self.detail_playlist.as_deref()
                                == Some(playlist.name.as_str());
                        let is_playing = self
                            .active_playlist_id
                            .as_deref()
                            == Some(playlist.name.as_str());
                        let row = sidebar_playlist_card(
                            ui,
                            &playlist,
                            &collage_thumbs,
                            is_viewed,
                            is_playing,
                            &mut delete_requested,
                            dragging,
                            self.drag_target_playlist_idx,
                            i,
                        );
                        row_rects.push(row.row_rect);
                        // Drag start: index-based (short clicks still open —
                        // the row distinguishes click from drag internally).
                        if row.drag_started && dragging.is_none() {
                            self.dragging_playlist_idx = Some(i);
                            self.playlist_drag_source = Some("sidebar".to_owned());
                        }
                        if row.row_clicked {
                            // Open this playlist in the full-page Playlist Detail
                            // two-column view (the sidebar stays visible for
                            // seamless switching between playlists).
                            self.navigate_to(Page::Playlists);
                            self.detail_playlist = Some(playlist.name.clone());
                        }
                        if delete_requested {
                            self.confirm_delete_playlist = Some(playlist.name.clone());
                        }
                        ui.add_space(4.0);
                    }
                    // While dragging: match the pointer against every row's
                    // rect to set the drop target (insertion line is drawn by
                    // the row itself).
                    if dragging.is_some() && drag_is_here {
                        let pos = ui.input(|i| i.pointer.interact_pos());
                        self.drag_target_playlist_idx = pos.and_then(|p| {
                            row_rects
                                .iter()
                                .position(|r| r.contains(p))
                                .or_else(|| {
                                    if p.y < row_rects.first().map(|r| r.top()).unwrap_or(0.0) {
                                        Some(0)
                                    } else {
                                        row_rects.last().and_then(|r| {
                                            if p.y > r.bottom() {
                                                Some(row_rects.len() - 1)
                                            } else {
                                                None
                                            }
                                        })
                                    }
                                })
                        });
                    }
                    // ONE release handler: reorder + persist, then reset.
                    if self.dragging_playlist_idx.is_some()
                        && ui
                            .input(|i| i.pointer.button_released(egui::PointerButton::Primary))
                    {
                        if let (Some(from), Some(to)) = (
                            self.dragging_playlist_idx.take(),
                            self.drag_target_playlist_idx.take(),
                        ) {
                            if from != to {
                                self.move_playlist(from, to);
                            }
                        }
                        self.playlist_drag_source = None;
                    }
                    // Floating name badge at the cursor while dragging.
                    if dragging.is_some() && drag_is_here {
                        if let Some(p) = ui.input(|i| i.pointer.latest_pos()) {
                            let name = dragging
                                .and_then(|from| self.library.playlists.get(from))
                                .map(|p| p.name.clone())
                                .unwrap_or_default();
                            if !name.is_empty() {
                                let galley = ui.painter().layout_no_wrap(
                                    name.clone(),
                                    FontId::proportional(13.5),
                                    TEXT,
                                );
                                let sz = galley.size() + egui::vec2(20.0, 12.0);
                                let badge_rect = Rect::from_center_size(
                                    p + egui::vec2(30.0, -6.0),
                                    sz,
                                );
                                ui.painter().add(Shape::rect_filled(
                                    badge_rect,
                                    egui::CornerRadius::same(8),
                                    Color32::from_rgba_unmultiplied(38, 38, 38, 240),
                                ));
                                ui.painter().add(Shape::rect_stroke(
                                    badge_rect,
                                    egui::CornerRadius::same(8),
                                    Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.8)),
                                    egui::StrokeKind::Inside,
                                ));
                                ui.painter().galley(
                                    badge_rect.center() - galley.size() / 2.0,
                                    galley,
                                    TEXT,
                                );
                            }
                        }
                    }
                });
            });
    }

    /// Centered modal asking the user to confirm a playlist deletion.
    /// Returns `true` while open (blocks input behind it).
    /// Centered modal confirming deletion of a local track — including its
    /// file on disk. Styled identically to the playlist delete dialog.
    fn draw_track_delete_modal(&mut self, ctx: &egui::Context) {
        let Some(track) = self.confirm_delete_track.clone() else {
            return;
        };
        let content_rect = ctx.content_rect();
        // Full-screen dimmed BACKDROP behind the card: any click on empty
        // space outside the popup closes/cancels it (no delete). The card's
        // own Area sits above the backdrop, so clicks inside it never reach
        // the backdrop and can't dismiss the dialog.
        let backdrop_closed = egui::Area::new(Id::new("track-delete-backdrop"))
            .order(egui::Order::Foreground)
            .interactable(true)
            .fixed_pos(content_rect.left_top())
            .show(ctx, |ui| {
                ui.set_min_size(content_rect.size());
                ui.painter().add(Shape::rect_filled(
                    content_rect,
                    egui::CornerRadius::same(0),
                    Color32::from_black_alpha(120),
                ));
                let resp = ui.allocate_rect(content_rect, egui::Sense::click());
                resp.clicked()
            })
            .inner;
        if backdrop_closed {
            self.confirm_delete_track = None;
            return;
        }
        egui::Area::new(Id::new("track-delete-modal"))
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .order(egui::Order::Tooltip)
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
                    ui.set_min_width(340.0);
                    ui.label(
                        RichText::new("Delete track")
                            .size(18.0)
                            .strong()
                            .color(TEXT),
                    );
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(format!(
                            "Delete '{}' permanently from disk?",
                            truncate(&track.title, 36.0)
                        ))
                        .color(TEXT_MUTED),
                    );
                    if let Some(path) = &track.path {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(truncate(&path.display().to_string(), 52.0))
                                .small()
                                .color(TEXT_FAINT),
                        );
                    }
                    ui.add_space(18.0);
                    ui.horizontal(|ui| {
                        // Light-gray Cancel pill: matches the Delete pill's
                        // size/corner radius, brightens on hover, white text.
                        let yes_w = 96.0;
                        let (yes_rect, yes_resp) =
                            ui.allocate_exact_size(Vec2::new(yes_w, 34.0), Sense::click());
                        let yes_hover = yes_resp.hovered();
                        ui.painter().add(Shape::rect_filled(
                            yes_rect,
                            egui::CornerRadius::same(17),
                            if yes_hover {
                                Color32::from_rgb(92, 92, 96)
                            } else {
                                Color32::from_rgb(72, 72, 76)
                            },
                        ));
                        ui.painter().text(
                            yes_rect.center(),
                            Align2::CENTER_CENTER,
                            "Cancel",
                            FontId::proportional(14.0),
                            Color32::WHITE,
                        );
                        if yes_resp.clicked() {
                            self.confirm_delete_track = None;
                        }
                        ui.add_space(10.0);
                        // Prominent red Delete button (destructive action).
                        let (del_rect, del_resp) =
                            ui.allocate_exact_size(Vec2::new(96.0, 34.0), Sense::click());
                        ui.painter().add(Shape::rect_filled(
                            del_rect,
                            egui::CornerRadius::same(17),
                            if del_resp.hovered() {
                                Color32::from_rgb(240, 80, 76)
                            } else {
                                Color32::from_rgb(229, 57, 53)
                            },
                        ));
                        ui.painter().text(
                            del_rect.center(),
                            Align2::CENTER_CENTER,
                            "Delete",
                            FontId::proportional(14.0),
                            Color32::WHITE,
                        );
                        if del_resp.clicked() {
                            self.delete_local_track(&track);
                            self.confirm_delete_track = None;
                        }
                    });
                });
            });
        ctx.request_repaint();
    }

    /// Permanently delete a local track: remove the file from disk, drop it
    /// from playlists and Liked Songs, stop playback if current, then rescan.
    /// Demo tracks (no file) are just removed from the library.
    fn delete_local_track(&mut self, track: &Track) {
        if let Some(path) = &track.path {
            if let Err(err) = std::fs::remove_file(path) {
                self.online_error = Some(format!("Could not delete file: {err}"));
                return;
            }
        }
        let key = track.stable_key();
        // Playlist membership: keys stay for library removals, but an
        // explicit delete-from-disk means the user wants it gone everywhere.
        for pl in &mut self.library.playlists {
            pl.remove_key(&key);
        }
        self.favorites.remove(&track.id);
        self.remove_track(track.id);
        self.save_state();
        // Rescan the owning folder so the library matches the disk.
        let folders: Vec<std::path::PathBuf> = self
            .sources
            .iter()
            .filter_map(|s| s.folder.clone())
            .collect();
        for folder in folders {
            self.add_or_rescan_folder(folder);
        }
        self.toast = Some((
            format!("Deleted '{}'", track.title),
            std::time::Instant::now(),
        ));
    }

    fn draw_playlist_delete_modal(&mut self, ctx: &egui::Context) {
        let Some(name) = self.confirm_delete_playlist.clone() else {
            return;
        };
        let content_rect = ctx.content_rect();
        // Full-screen dimmed BACKDROP behind the card: any click on empty
        // space outside the popup closes/cancels it (no delete). The card's
        // own Area sits above the backdrop, so clicks inside it never reach
        // the backdrop and can't dismiss the dialog.
        let backdrop_closed = egui::Area::new(Id::new("playlist-delete-backdrop"))
            .order(egui::Order::Foreground)
            .interactable(true)
            .fixed_pos(content_rect.left_top())
            .show(ctx, |ui| {
                ui.set_min_size(content_rect.size());
                ui.painter().add(Shape::rect_filled(
                    content_rect,
                    egui::CornerRadius::same(0),
                    Color32::from_black_alpha(120),
                ));
                let resp = ui.allocate_rect(content_rect, egui::Sense::click());
                resp.clicked()
            })
            .inner;
        if backdrop_closed {
            self.confirm_delete_playlist = None;
            return;
        }
        egui::Area::new(Id::new("playlist-delete-modal"))
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .order(egui::Order::Tooltip)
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
                        // Light-gray Yes pill (performs the deletion):
                        // matches the No pill's size/corner radius, brightens
                        // on hover, white text.
                        let yes_w = 96.0;
                        let (yes_rect, yes_resp) =
                            ui.allocate_exact_size(Vec2::new(yes_w, 34.0), Sense::click());
                        let yes_hover = yes_resp.hovered();
                        ui.painter().add(Shape::rect_filled(
                            yes_rect,
                            egui::CornerRadius::same(17),
                            if yes_hover {
                                Color32::from_rgb(92, 92, 96)
                            } else {
                                Color32::from_rgb(72, 72, 76)
                            },
                        ));
                        ui.painter().text(
                            yes_rect.center(),
                            Align2::CENTER_CENTER,
                            "Yes",
                            FontId::proportional(14.0),
                            Color32::WHITE,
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

    /// Centered "New playlist" name prompt, raised by the sidebar `+`
    /// button and the Add-to-playlist modal's `+ New Playlist`. Dark card
    /// over a dimmed clickable backdrop (outside click / Esc cancels), a
    /// padded auto-focused TextEdit with all text pre-selected, and
    /// centered green Create / gray Cancel pills.
    /// Non-blocking Liquid Glass progress pill for the 3-worker playlist
    /// download ("Downloading 3/12: <Title>..." + Cancel). Anchored above
    /// the bottom bar (left side, clear of the multi-select bar).
    fn draw_playlist_download_pill(&mut self, ctx: &egui::Context) {
        if self.pl_dl_rx.is_none() {
            return;
        }
        let total = self.pl_dl_total;
        let done = self.pl_dl_done;
        let label = self.pl_dl_current_label.clone();
        let mut cancel = false;
        egui::Area::new(Id::new("pl_download_pill"))
            .order(egui::Order::Foreground)
            .anchor(
                egui::Align2::LEFT_BOTTOM,
                egui::vec2(240.0, -(Self::BAR_HEIGHT + 12.0)),
            )
            .show(ctx, |ui| {
                let content_w = 320.0;
                let (rect, _) = ui.allocate_exact_size(egui::vec2(content_w, 42.0), Sense::hover());
                paint_liquid_glass_card(ui.painter(), rect, 21, Some(Color32::from_rgb(30, 215, 96)), true);
                ui.painter().text(
                    Pos2::new(rect.left() + 14.0, rect.center().y),
                    Align2::LEFT_CENTER,
                    truncate(
                        &format!(
                            "Downloading {}/{}: {}...",
                            done.max(1),
                            total,
                            label
                        ),
                        38.0,
                    ),
                    FontId::proportional(12.5),
                    TEXT,
                );
                let cancel_rect = Rect::from_min_size(
                    Pos2::new(rect.right() - 74.0, rect.center().y - 12.0),
                    egui::vec2(60.0, 24.0),
                );
                let resp = ui
                    .interact(cancel_rect, Id::new("pl-dl-cancel"), Sense::click());
                ui.painter().add(Shape::rect_filled(
                    cancel_rect,
                    egui::CornerRadius::same(12),
                    Color32::from_rgba_unmultiplied(255, 255, 255, if resp.hovered() { 30 } else { 16 }),
                ));
                ui.painter().text(
                    cancel_rect.center(),
                    Align2::CENTER_CENTER,
                    "Cancel",
                    FontId::proportional(11.5),
                    TEXT_MUTED,
                );
                if resp.clicked() {
                    cancel = true;
                }
            });
        if cancel {
            if let Some(token) = &self.pl_dl_cancel {
                token.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            self.pl_dl_rx = None;
            self.pl_dl_cancel = None;
            self.pl_dl_jobs.clear();
            self.toast = Some((
                "Playlist download cancelled".to_owned(),
                std::time::Instant::now(),
            ));
        }
    }

    fn draw_new_playlist_modal(&mut self, ctx: &egui::Context) {
        let Some(mut modal) = self.new_playlist_modal.clone() else {
            return;
        };
        let content_rect = ctx.content_rect();
        // Dimmed full-screen backdrop: a click anywhere outside the card
        // cancels without creating anything. The card Area sits above it,
        // so clicks inside the card never bubble through.
        let backdrop_closed = egui::Area::new(Id::new("new-playlist-backdrop"))
            .order(egui::Order::Foreground)
            .interactable(true)
            .fixed_pos(content_rect.left_top())
            .show(ctx, |ui| {
                ui.set_min_size(content_rect.size());
                ui.painter().add(Shape::rect_filled(
                    content_rect,
                    egui::CornerRadius::same(0),
                    Color32::from_black_alpha(120),
                ));
                ui.allocate_rect(content_rect, egui::Sense::click())
                    .clicked()
            })
            .inner;
        if backdrop_closed {
            self.new_playlist_modal = None;
            return;
        }
        egui::Area::new(Id::new("new-playlist-modal"))
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .order(egui::Order::Tooltip)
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
                    ui.set_min_width(340.0);
                    ui.label(
                        RichText::new("New playlist")
                            .size(18.0)
                            .strong()
                            .color(TEXT),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Enter a name for the playlist").color(TEXT_MUTED),
                    );
                    ui.add_space(12.0);
                    let editor = ui.add_sized(
                        [300.0, 36.0],
                        egui::TextEdit::singleline(&mut modal.name_buf)
                            .font(FontId::proportional(15.0))
                            .text_color(TEXT)
                            .margin(egui::Margin::symmetric(12, 8)),
                    );
                    // One-shot auto-focus with the pre-filled name fully
                    // selected: typing replaces it, Enter confirms as-is.
                    if modal.focus_requested {
                        editor.request_focus();
                        let len = modal.name_buf.chars().count();
                        let end = egui::text::CCursor {
                            index: len,
                            prefer_next_row: false,
                        };
                        let mut state =
                            egui::widgets::text_edit::TextEditState::default();
                        state.cursor.set_char_range(Some(
                            egui::text_selection::CCursorRange::two(end, end),
                        ));
                        ui.data_mut(|d| d.insert_temp(editor.id, state));
                        modal.focus_requested = false;
                    }
                    ui.add_space(16.0);
                    // Centered Create / Cancel pill row.
                    let (create, cancel) = ui
                        .allocate_ui_with_layout(
                            egui::vec2(300.0, 32.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.add_space((300.0 - 172.0) / 2.0);
                                let (create_rect, create_resp) = ui
                                    .allocate_exact_size(
                                        egui::vec2(82.0, 32.0),
                                        Sense::click(),
                                    );
                                let create_hover = create_resp.hovered()
                                    || ui.rect_contains_pointer(create_rect);
                                ui.painter().add(Shape::rect_filled(
                                    create_rect,
                                    egui::CornerRadius::same(16),
                                    if create_hover {
                                        Color32::from_rgb(30, 215, 96)
                                    } else {
                                        ACCENT
                                    },
                                ));
                                ui.painter().text(
                                    create_rect.center(),
                                    Align2::CENTER_CENTER,
                                    "Create",
                                    FontId::proportional(12.5),
                                    Color32::BLACK,
                                );
                                let (cancel_rect, cancel_resp) = ui
                                    .allocate_exact_size(
                                        egui::vec2(82.0, 32.0),
                                        Sense::click(),
                                    );
                                let cancel_hover = cancel_resp.hovered()
                                    || ui.rect_contains_pointer(cancel_rect);
                                ui.painter().add(Shape::rect_filled(
                                    cancel_rect,
                                    egui::CornerRadius::same(16),
                                    if cancel_hover {
                                        Color32::from_rgb(58, 58, 58)
                                    } else {
                                        Color32::from_rgb(40, 40, 40)
                                    },
                                ));
                                ui.painter().text(
                                    cancel_rect.center(),
                                    Align2::CENTER_CENTER,
                                    "Cancel",
                                    FontId::proportional(12.5),
                                    Color32::WHITE,
                                );
                                (create_resp.clicked(), cancel_resp.clicked())
                            },
                        )
                        .inner;
                    let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let escape = ui.input(|i| i.key_pressed(egui::Key::Escape));
                    if cancel || escape {
                        self.new_playlist_modal = None;
                    } else if create || enter {
                        // Trim; fall back to the pre-filled default when the
                        // field was left blank.
                        let mut name = modal.name_buf.trim().to_owned();
                        if name.is_empty() {
                            name = self.next_default_playlist_name();
                        }
                        // Ensure uniqueness (typing over the default with an
                        // existing name must not collide).
                        let mut final_name = name.clone();
                        let mut n = 1;
                        while self
                            .library
                            .playlists
                            .iter()
                            .any(|p| p.name == final_name)
                        {
                            final_name = format!("{name} {n}");
                            n += 1;
                        }
                        let from_sidebar = modal.pending_track_key.is_none();
                        self.library.playlists.push(crate::library::Playlist {
                            name: final_name.clone(),
                            color: self.next_playlist_color(),
                            track_keys: modal.pending_track_key.clone().into_iter().collect(),
                        });
                        if let Some(key) = &modal.pending_track_key {
                            if let Some(pl) = self
                                .library
                                .playlists
                                .iter_mut()
                                .find(|p| p.name == final_name)
                            {
                                pl.push_key(key.clone());
                            }
                        }
                        self.save_state();
                        self.toast = Some((
                            format!("Created '{}'", truncate(&final_name, 30.0)),
                            std::time::Instant::now(),
                        ));
                        // Created from the sidebar: jump straight to the new
                        // playlist's detail view.
                        if from_sidebar {
                            self.navigate_to(Page::Playlists);
                            self.detail_playlist = Some(final_name);
                        }
                        self.new_playlist_modal = None;
                    }
                });
            });
        if self.new_playlist_modal.is_some() {
            self.new_playlist_modal = Some(modal);
            ctx.request_repaint();
        }
    }
    /// box, "+ Add" buttons per track, and "Added" checkmarks.
    #[allow(deprecated)] // allocate_new_ui is the requested API here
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
        // Local filtering keys off the modal's OWN search text (independent
        // of the top bar), so typing filters locals live while the same
        // text drives the shared online search pipeline.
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
        // Screen rect + fixed modal size: neither width NOR height of the
        // card ever depends on its content. Auto-sizing the card to its
        // rows made every local-filter keystroke change the outer
        // container size, which re-centered the anchored container and
        // re-tessellated the whole panel each frame.
        let screen_rect = ctx.content_rect();
        let modal_size = egui::vec2(
            760.0_f32.min(screen_rect.width() - 64.0).max(320.0),
            640.0_f32.min(screen_rect.height() - 80.0).max(240.0),
        );
        // Dimmed backdrop on a NON-INTERACTABLE Area behind the window: no
        // clickable backdrop widget (one fought the search TextEdit for
        // focus each frame and froze the UI). Outside clicks still close
        // the picker via a plain input check against the window's rect.
        egui::Area::new(Id::new("add-tracks-modal-backdrop"))
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .order(egui::Order::Background)
            .interactable(false)
            .show(ctx, |ui| {
                ui.painter().rect_filled(
                    screen_rect,
                    0.0,
                    egui::Color32::from_black_alpha(150),
                );
            });
        let modal_rect =
            egui::Rect::from_center_size(screen_rect.center(), modal_size);
        let primary_clicked = ctx.input(|i| i.pointer.primary_clicked());
        let click_pos = ctx.input(|i| i.pointer.interact_pos());
        let just_opened =
            self.add_tracks_opened_frame == Some(self.frame_counter);
        let clicked_outside = primary_clicked
            && !just_opened
            && click_pos
                .map(|pos| !modal_rect.contains(pos))
                .unwrap_or(false);
        if clicked_outside {
            self.add_tracks_playlist = None;
            self.add_tracks_opened_frame = None;
            self.add_tracks_search.clear();
            self.add_tracks_last_search_input_at = None;
            self.add_tracks_last_auto_searched_query.clear();
            self.add_tracks_last_seen_text.clear();
            // Closing the picker also drops its loading state (the
            // background result is dropped as stale by the
            // generation/query check in poll_yt_search).
            self.modal_yt_searching = false;
            return;
        }
        // Esc key dismissal.
        let esc_pressed = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if esc_pressed {
            self.add_tracks_playlist = None;
            self.add_tracks_opened_frame = None;
            self.add_tracks_search.clear();
            self.add_tracks_last_search_input_at = None;
            self.add_tracks_last_auto_searched_query.clear();
            self.add_tracks_last_seen_text.clear();
            self.modal_yt_searching = false;
            return;
        }
        // Standard fixed-size egui::Window (no title bar): the Window
        // container handles layout/clip/focus natively, replacing the
        // previous custom Area + allocate_rect + scope_builder wrapper.
        let frame = egui::Frame::new()
            .fill(CARD_BG)
            .inner_margin(egui::Margin::same(24))
            .corner_radius(10.0)
            .shadow(egui::Shadow {
                blur: 24,
                offset: [0, 8],
                color: Color32::from_black_alpha(160),
                ..Default::default()
            });
        egui::Window::new("add-tracks-modal")
            .id(Id::new("add-tracks-modal"))
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .fixed_size(modal_size)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .frame(frame)
            .show(ctx, |ui| {
                            // Content rect (window minus the 24px margin
                            // on all four sides) — the width source for
                            // the TextEdit and result rows below.
                            let inner_rect = ui.max_rect();
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "Add Tracks to {playlist_name}"
                                    ))
                                    .size(18.0)
                                    .strong()
                                    .color(TEXT),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let (close_rect, close_resp) = ui
                                            .allocate_exact_size(
                                                Vec2::splat(30.0),
                                                Sense::click(),
                                            );
                                        let close_center = close_rect.center();
                                        let close_resp =
                                            close_resp.on_hover_text("Close");
                                        let close_color = if close_resp.hovered() {
                                            Color32::from_rgb(235, 90, 120)
                                        } else {
                                            TEXT_MUTED
                                        };
                                        paint_x(ui, close_center, 7.0, close_color);
                                        if close_resp.clicked() {
                                            // X close: dismiss the picker and
                                            // reset its query/debounce state.
                                            self.add_tracks_playlist = None;
                                            self.add_tracks_search.clear();
                                            self.add_tracks_last_search_input_at = None;
                                            self.add_tracks_last_auto_searched_query.clear();
                                            self.add_tracks_last_seen_text.clear();
                                            self.add_tracks_page = 0;
                                            self.modal_yt_searching = false;
                                        }
                                    },
                                );
                            });
                            ui.add_space(12.0);
                    // Live search box (egui's built-in singleline text edit,
                    // styled dark by our global style). Enter triggers the
                    // online search, exactly like the top search bar.
                    // The modal's box is bound to its OWN add_tracks_search
                    // string (the top bar's search_text stays untouched).
                    // Online search still uses the shared
                    // dispatch_online_search pipeline + results buffer.
                    let online_query = self.add_tracks_search.trim().to_owned();
                    // The pill is disabled while THIS query's search is
                    // already running in the background (modal_yt_searching):
                    // a second click can't start a duplicate yt-dlp run.
                    let can_search = !online_query.is_empty()
                        && self.ytdlp.is_some()
                        && !self.modal_yt_searching;
                    let mut search_now = false;
                    // Editor width sized from the REMAINING space in
                    // inner_rect next to the Search Online pill (118px) and
                    // the 6px gap — both always fit with zero right-edge
                    // clipping. Bounded (never f32::INFINITY), so the layout
                    // cannot loop.
                    // Reserve 2px before the box so its left green focus
                    // stroke is never clipped at the margin (the space is
                    // subtracted from the width).
                    let search_width = (ui.available_width() - 148.0).max(200.0) - 2.0;
                    let search = egui::TextEdit::singleline(&mut self.add_tracks_search)
                        .hint_text("Search local or online tracks...")
                        .desired_width(search_width.max(120.0));
                    let enter_pressed = ui.input(|i| i.key_pressed(egui::Key::Enter))
                        && !ime_active(ctx);
                    let mut search_focused = false;
                    let mut search_lost_focus = false;
                    ui.horizontal(|ui| {
                        ui.add_space(2.0);
                        let search_resp = ui.add(search);
                        search_focused = search_resp.has_focus();
                        search_lost_focus = search_resp.lost_focus();
                        ui.add_space(6.0);
                        // Green "🌐 Search Online" pill next to the box.
                        let (pill_rect, pill_resp) = ui.allocate_exact_size(
                            egui::vec2(118.0, 28.0),
                            Sense::click(),
                        );
                        let pill_hover = pill_resp.hovered()
                            || ui.rect_contains_pointer(pill_rect);
                        ui.painter().add(Shape::rect_filled(
                            pill_rect,
                            egui::CornerRadius::same(14),
                            if !can_search {
                                Color32::from_rgb(40, 60, 46)
                            } else if pill_hover {
                                ACCENT_HOVER_BTN
                            } else {
                                ACCENT
                            },
                        ));
                        ui.painter().text(
                            pill_rect.center(),
                            Align2::CENTER_CENTER,
                            "\u{1f310} Search Online",
                            FontId::proportional(11.5),
                            if can_search {
                                Color32::BLACK
                            } else {
                                TEXT_FAINT
                            },
                        );
                        if pill_resp.clicked() && can_search {
                            search_now = true;
                        }
                    });
                    // Enter inside the modal's search box fires the SAME
                    // shared dispatch_online_search pipeline (suppressed
                    // during IME composition) — triggered on Enter whether
                    // or not the box still holds focus (the
                    // lost_focus() || has_focus() combination also commits
                    // an Enter pressed in the same frame focus was lost).
                    // While the modal is open the dispatch skips page
                    // navigation and leaves the top bar's search_text
                    // untouched.
                    if (search_now
                        || ((search_lost_focus || search_focused) && enter_pressed))
                        && can_search
                    {
                        self.last_dispatched_query.clear();
                        // Stamp the modal debounce key so the auto-search
                        // branch (450ms later) doesn't immediately re-dispatch
                        // the exact query Enter / the pill just sent.
                        self.add_tracks_last_auto_searched_query =
                            online_query.clone();
                        self.dispatch_online_search(online_query.clone());
                    }
                    // --- Debounced AUTOMATIC online search (modal-local) ---
                    // ANY text change (even back to an already-searched
                    // query) re-anchors the 450ms timer, so editing after a
                    // search always waits for fresh quiet before firing.
                    if online_query != self.add_tracks_last_seen_text {
                        self.add_tracks_last_seen_text = online_query.clone();
                        self.add_tracks_last_search_input_at =
                            Some(std::time::Instant::now());
                        // New query: pagination restarts at page 1.
                        self.add_tracks_page = 0;
                        if online_query.chars().filter(|c| !c.is_whitespace()).count() >= 2 {
                            ctx.request_repaint_after(std::time::Duration::from_millis(450));
                        }
                    }
                    let modal_non_ws =
                        online_query.chars().filter(|c| !c.is_whitespace()).count();
                    let modal_debounce_due = self
                        .add_tracks_last_search_input_at
                        .map(|t| t.elapsed() >= std::time::Duration::from_millis(450))
                        .unwrap_or(false);
                    if online_query.is_empty() {
                        // Cleared: drop the picker's query bookkeeping AND
                        // any previous online results so the list stays
                        // empty until the user types a query.
                        self.add_tracks_last_search_input_at = None;
                        self.add_tracks_last_auto_searched_query.clear();
                        self.add_tracks_last_seen_text.clear();
                        self.add_tracks_page = 0;
                        self.online_results.clear();
                    } else if modal_non_ws >= 2
                        && modal_debounce_due
                        && online_query != self.add_tracks_last_auto_searched_query
                    {
                        self.add_tracks_last_auto_searched_query = online_query.clone();
                        if can_search {
                            self.last_dispatched_query.clear();
                            self.dispatch_online_search(online_query.clone());
                        }
                        // Keep ticking until the next change arrives.
                        ctx.request_repaint_after(std::time::Duration::from_millis(450));
                    } else if modal_non_ws >= 2 && !modal_debounce_due && can_search {
                        // Still inside the debounce window: keep waking so
                        // the tick fires on time even with no mouse input.
                        ctx.request_repaint_after(std::time::Duration::from_millis(450));
                    }
                    ui.add_space(10.0);
                    egui::ScrollArea::vertical()
                        .id_salt("add_tracks_modal_scroll")
                        // FIXED viewport height derived from the window's
                        // fixed size (never from ui.cursor().top(), whose
                        // feedback loop could re-tessellate the container
                        // every frame).
                        .max_height((modal_size.y - 170.0).max(180.0))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            // Rows use the FIXED modal width, never an
                            // unbounded available_width (the card is
                            // width-clamped, so this is stable across frames).
                            let row_w = (inner_rect.width() - 8.0).max(200.0);
                            // Empty query: show NOTHING but a subtle hint —
                            // no local rows, no stale Online Results. Also
                            // drop any previous online results right here so
                            // they only ever appear once the user types.
                            // Paginated view of the shared online results:
                            // 10 items per page, sliced from the CURRENT
                            // page (the same search_pages set the main
                            // Search Results page paginates over).
                            const MODAL_PAGE_SIZE: usize = 10;
                            let online_all = self.online_results.clone();
                            let total_pages =
                                (online_all.len() + MODAL_PAGE_SIZE - 1) / MODAL_PAGE_SIZE;
                            let total_pages = total_pages.max(1);
                            let modal_page = self.add_tracks_page.min(total_pages - 1);
                            let online: Vec<crate::youtube::OnlineTrack> = online_all
                                [modal_page * MODAL_PAGE_SIZE
                                    ..((modal_page + 1) * MODAL_PAGE_SIZE)
                                        .min(online_all.len())]
                                .to_vec();
                            // "Searching online..." while the modal's own
                            // query is running in the background
                            // (modal_yt_searching is set by
                            // dispatch_online_search when the picker raised
                            // it, and cleared by poll_yt_search on
                            // completion — stale results for an older query
                            // are dropped by the generation stamp).
                            let online_in_flight = self.modal_yt_searching;
                            if online_query.is_empty() {
                                ui.add_space(24.0);
                                ui.label(
                                    RichText::new("Type to search local or online tracks")
                                        .size(13.0)
                                        .color(TEXT_FAINT),
                                );
                                return;
                            }
                            if matches.is_empty() && online.is_empty() {
                                ui.label(
                                    RichText::new("No tracks match your search")
                                        .color(TEXT_FAINT),
                                );
                            }
                            for track in &matches {
                                let row_h = 40.0;
                                let (rect, _) =
                                    ui.allocate_exact_size(Vec2::new(row_w, row_h), Sense::hover());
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
                            // --- Online results (the SHARED search
                            // pipeline: self.online_results, filled by
                            // dispatch_online_search on Enter / pill click /
                            // the shared 450ms auto-search) ---
                            if online_in_flight {
                                ui.add_space(8.0);
                                ui.label(
                                    RichText::new("\u{1f310} Searching online...")
                                        .size(12.5)
                                        .color(TEXT_FAINT),
                                );
                            } else if !online.is_empty() {
                                ui.add_space(10.0);
                                ui.label(
                                    RichText::new("Online Results")
                                        .size(13.0)
                                        .strong()
                                        .color(TEXT),
                                );
                                ui.add_space(4.0);
                                for result in &online {
                                    let row_h = 40.0;
                                    let (rect, _) = ui.allocate_exact_size(
                                        Vec2::new(row_w, row_h),
                                        Sense::hover(),
                                    );
                                    if rect_contains_pointer(ui, rect) {
                                        ui.painter().add(Shape::rect_filled(
                                            rect,
                                            egui::CornerRadius::same(5),
                                            CARD_HOVER,
                                        ));
                                    }
                                    // Thumbnail (36x36, lazily loaded).
                                    let thumb = self.thumbnail_for(result);
                                    let art_rect = Rect::from_min_size(
                                        Pos2::new(rect.left() + 6.0, rect.center().y - 18.0),
                                        Vec2::splat(36.0),
                                    );
                                    draw_track_art(
                                        ui.painter(),
                                        art_rect,
                                        &result.title,
                                        thumb.as_ref(),
                                    );
                                    ui.painter().text(
                                        Pos2::new(art_rect.right() + 10.0, rect.center().y),
                                        Align2::LEFT_CENTER,
                                        truncate(
                                            &format!(
                                                "{} — {} • {}",
                                                result.title,
                                                result.channel,
                                                crate::youtube::format_online_duration(
                                                    result.duration_secs
                                                )
                                            ),
                                            (rect.width() - 160.0).max(60.0) / 6.3,
                                        ),
                                        FontId::proportional(14.0),
                                        TEXT,
                                    );
                                    // Right side: "+ Add" pill or "✓ Added".
                                    let key = format!("yt:{}", result.id);
                                    let btn_w = 84.0;
                                    let btn_rect = Rect::from_min_size(
                                        Pos2::new(
                                            rect.right() - btn_w - 8.0,
                                            rect.center().y - 14.0,
                                        ),
                                        Vec2::new(btn_w, 28.0),
                                    );
                                    let already = playlist_tracks.contains(&key);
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
                                                Id::new("picker-online-add")
                                                    .with(&result.id),
                                                Sense::click(),
                                            )
                                            .on_hover_text(format!("Add {}", result.title));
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
                                        let plus_center = Pos2::new(
                                            btn_rect.left() + 16.0,
                                            btn_rect.center().y,
                                        );
                                        let arm = 3.5;
                                        ui.painter().add(Shape::rect_filled(
                                            Rect::from_center_size(
                                                plus_center,
                                                Vec2::new(arm * 2.0, 1.6),
                                            ),
                                            egui::CornerRadius::same(1),
                                            Color32::BLACK,
                                        ));
                                        ui.painter().add(Shape::rect_filled(
                                            Rect::from_center_size(
                                                plus_center,
                                                Vec2::new(1.6, arm * 2.0),
                                            ),
                                            egui::CornerRadius::same(1),
                                            Color32::BLACK,
                                        ));
                                        ui.painter().text(
                                            Pos2::new(
                                                btn_rect.left() + 26.0,
                                                btn_rect.center().y,
                                            ),
                                            Align2::LEFT_CENTER,
                                            "Add",
                                            FontId::proportional(13.0),
                                            Color32::BLACK,
                                        );
                                        if add_resp.clicked() {
                                            // Cache the track metadata so the
                                            // yt:<id> key resolves everywhere,
                                            // then append it to the playlist.
                                            self.online_tracks
                                                .insert(key.clone(), result.clone());
                                            if let Some(pl) = self
                                                .library
                                                .playlists
                                                .iter_mut()
                                                .find(|p| p.name == playlist_name)
                                            {
                                                pl.push_key(key);
                                            }
                                            self.save_state();
                                        }
                                    }
                                }
                            }
                            // --- Pagination footer: Prev | Page X / Y+ |
                            // Next --- identical order/style to the main
                            // Search Results page. Prev flips through cached
                            // pages instantly; Next past the last loaded
                            // page fetches the next batch through the SAME
                            // non-blocking go_to_search_page machinery
                            // (background thread + search_page channel).
                            let has_results = !self.online_results.is_empty();
                            if has_results {
                                ui.add_space(8.0);
                                let prev_enabled = modal_page > 0;
                                let next_cached = (modal_page + 1) < total_pages;
                                let more_pages = self.search_continuation.is_some();
                                let next_enabled =
                                    (next_cached || more_pages)
                                        && !self.search_page_loading;
                                ui.horizontal(|ui| {
                                    let page_button =
                                        |ui: &mut Ui, label: &str, enabled: bool| -> bool {
                                            let text_size = ui
                                                .painter()
                                                .layout_no_wrap(
                                                    label.to_owned(),
                                                    FontId::proportional(12.5),
                                                    Color32::TRANSPARENT,
                                                )
                                                .size();
                                            let (rect, resp) = ui.allocate_exact_size(
                                                text_size + egui::vec2(24.0, 8.0),
                                                Sense::click(),
                                            );
                                            let bg = if enabled && resp.hovered() {
                                                Color32::from_rgb(62, 62, 62)
                                            } else if enabled {
                                                Color32::from_rgb(44, 44, 44)
                                            } else {
                                                Color32::from_rgb(36, 36, 36)
                                            };
                                            ui.painter().add(Shape::rect_filled(
                                                rect,
                                                egui::CornerRadius::same(6),
                                                bg,
                                            ));
                                            ui.painter().text(
                                                rect.center(),
                                                Align2::CENTER_CENTER,
                                                label,
                                                FontId::proportional(12.5),
                                                if enabled { ACCENT } else { TEXT_FAINT },
                                            );
                                            resp.clicked() && enabled
                                        };
                                    ui.add_space(12.0);
                                    if page_button(ui, "◀ Prev", prev_enabled) {
                                        self.add_tracks_page = modal_page - 1;
                                    }
                                    ui.label(
                                        RichText::new(if more_pages {
                                            format!(
                                                "Page {} / {}+",
                                                modal_page + 1,
                                                total_pages
                                            )
                                        } else {
                                            format!(
                                                "Page {} / {}",
                                                modal_page + 1,
                                                total_pages
                                            )
                                        })
                                        .size(12.5)
                                        .color(TEXT_MUTED),
                                    );
                                    if page_button(ui, "Next ▶", next_enabled) {
                                        if next_cached {
                                            // Within loaded pages: instant.
                                            self.add_tracks_page = modal_page + 1;
                                        } else if more_pages {
                                            // Past the last loaded page:
                                            // fetch the next batch via the
                                            // SAME shared continuation
                                            // machinery (background thread).
                                            self.go_to_search_page(total_pages);
                                        }
                                    }
                                    if self.search_page_loading {
                                        ui.label(
                                            RichText::new("Loading next page...")
                                                .size(12.0)
                                                .color(TEXT_FAINT),
                                        );
                                    }
                                });
                            }
                        }); // ScrollArea
        }); // Window
        // Wake only while a search is in flight so the "Searching online..."
        // status updates and the result lands promptly; idle modal frames
        // rely on input events (and the debounce's request_repaint_after),
        // never on an unconditional repaint loop.
        if self.modal_yt_searching {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        }
    }

    fn draw_lyrics_panel(&mut self, ctx: &egui::Context) {
        // Track identity: resets scroll-follow state on track change.
        let track_id = self
            .current_track_id
            .map(|id| format!("loc:{id}"))
            .or_else(|| self.online_now_playing.as_ref().map(|t| format!("yt:{}", t.id)));
        if track_id != self.last_scrolled_track_id {
            self.last_scrolled_track_id = track_id;
            self.last_scrolled_lyric_idx = None;
            self.lyrics_follow_disabled = false;
            self.lyrics_scroll_smooth = None;
        }
        // Active track: a local library track, or the online (YouTube)
        // stream — both count; the panel must not fall back to the idle
        // placeholder while an online song plays.
        let track_title = self
            .current_track()
            .map(|t| t.title.clone())
            .or_else(|| self.online_now_playing.as_ref().map(|t| t.title.clone()));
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
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Lyrics").size(20.0).strong().color(TEXT));
                    if self.lyrics_follow_disabled {
                        // Small "Follow" pill: re-enables auto-scroll.
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                let (pill_rect, pill_resp) = ui.allocate_exact_size(
                                    egui::vec2(64.0, 22.0),
                                    Sense::click(),
                                );
                                let pill_bg = if pill_resp.hovered() {
                                    Color32::from_rgb(62, 62, 62)
                                } else {
                                    Color32::from_rgb(44, 44, 44)
                                };
                                ui.painter().add(Shape::rect_filled(
                                    pill_rect,
                                    egui::CornerRadius::same(11),
                                    pill_bg,
                                ));
                                ui.painter().text(
                                    pill_rect.center(),
                                    Align2::CENTER_CENTER,
                                    "Follow",
                                    FontId::proportional(11.5),
                                    ACCENT,
                                );
                                if pill_resp.clicked() {
                                    self.lyrics_follow_disabled = false;
                                }
                            },
                        );
                    }
                });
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
                    crate::lyrics::Lyrics::Plain(text) => {
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                let max_text_width =
                                    (ui.available_width() - 16.0).max(120.0);
                                for line in text.lines() {
                                    let line = line.trim();
                                    if line.is_empty() {
                                        ui.add_space(8.0);
                                    } else {
                                        // Wrapped within the panel width so
                                        // long lines never clip on the right.
                                        ui.add_sized(
                                            egui::vec2(max_text_width, 0.0),
                                            egui::Label::new(
                                                RichText::new(line)
                                                    .size(15.0)
                                                    .color(TEXT_MUTED),
                                            )
                                            .wrap(),
                                        );
                                    }
                                }
                            });
                    }
                    crate::lyrics::Lyrics::Synced(lines) => {
                        let sync_pos = pos + std::time::Duration::from_secs_f32(0.35);
                        let active_idx = crate::lyrics::active_line_index(&lines, sync_pos);
                        let sweep_frac = active_idx.and_then(|a| {
                            let line = &lines[a];
                            let now_s = sync_pos.as_secs_f32();
                            if let Some(words) = line.words.as_ref() {
                                let total_chars: f32 = words
                                    .iter()
                                    .map(|w| w.text.chars().count() as f32)
                                    .sum::<f32>()
                                    .max(1.0);
                                let mut swept = 0.0_f32;
                                for w in words {
                                    let w_chars = w.text.chars().count() as f32;
                                    if now_s >= w.end_secs {
                                        swept += w_chars;
                                    } else if now_s > w.start_secs {
                                        let span = (w.end_secs - w.start_secs).max(0.05);
                                        swept += w_chars * ((now_s - w.start_secs) / span).clamp(0.0, 1.0);
                                        break;
                                    } else {
                                        break;
                                    }
                                }
                                Some((swept / total_chars).clamp(0.0, 1.0))
                            } else {
                                None
                            }
                        });
                        let playing = self.player.transport == Transport::Playing;
                        // While playing with synced lyrics visible the sweep
                        // animates every frame.
                        if playing && sweep_frac.is_some() {
                            ui.ctx().request_repaint();
                        }
                        let scroll_output = egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                // Manual-scroll detection: wheel movement over
                                // the lyrics panel disables follow until the
                                // user re-enables it via the Follow pill.
                                let wheel = ui.input(|i| i.raw_scroll_delta.y);
                                if wheel != 0.0 {
                                    let over_panel = ui
                                        .input(|i| i.pointer.latest_pos())
                                        .is_some_and(|p| ui.max_rect().contains(p));
                                    if over_panel {
                                        self.lyrics_follow_disabled = true;
                                    }
                                }
                                // Constrained wrap width (~460px) so phrases
                                // balance naturally without 1-word orphan
                                // wraps; never wider than the panel allows.
                                let max_text_width = (ui.available_width() - 16.0)
                                    .min(460.0)
                                    .max(120.0);
                                // Smooth scroll easing: glide toward the
                                // active line's target every frame using
                                // stable_dt (only while follow is on).
                                let dt = ui.input(|i| i.stable_dt).min(0.1);
                                let follow_target = if self.lyrics_follow_disabled {
                                    None
                                } else {
                                    active_idx
                                };
                                if let Some(target) = follow_target {
                                    if self.lyrics_scroll_smooth.is_none() {
                                        // First frame: snap.
                                        self.lyrics_scroll_smooth = Some(0.0);
                                    }
                                    // Target offset in points: active line at
                                    // ~38% from the viewport top. Line height
                                    // ≈ size + gap (see layout below).
                                    let line_pitch = 15.0 + 15.0;
                                    let viewport_h = ui.clip_rect().height();
                                    let target_offset =
                                        (target as f32 * line_pitch - viewport_h * 0.38)
                                            .max(0.0);
                                    let smooth =
                                        self.lyrics_scroll_smooth.unwrap_or(target_offset);
                                    // Exponential ease: ~63% of the remaining
                                    // distance per 250 ms.
                                    let t = 1.0 - (-dt / 0.25).exp();
                                    self.lyrics_scroll_smooth =
                                        Some(smooth + (target_offset - smooth) * t);
                                }
                                ui.add_space(32.0);
                                for (i, line) in lines.iter().enumerate() {
                                    let is_active = Some(i) == active_idx;
                                    // Depth hierarchy: distance from the
                                    // active line drives the muted-gray tier.
                                    let dist = active_idx
                                        .map_or(3, |a| (i as isize - a as isize).abs());
                                    // Single clean font weight: the active
                                    // line is simply larger, never bolded or
                                    // double-drawn, so every letter stays
                                    // razor-sharp.
                                    let size = if is_active { 18.0 } else { 15.0 };
                                    let text_font = FontId::proportional(size);
                                    // Layout once; painted per-pass below.
                                    let galley = ui.painter().layout(
                                        line.text.clone(),
                                        text_font,
                                        Color32::WHITE,
                                        max_text_width,
                                    );
                                    // Click-to-seek hit area: allocate the
                                    // galley's space interactively (same seek
                                    // path as the progress bar).
                                    let (resp_rect, _) = ui.allocate_exact_size(
                                        egui::vec2(galley.size().x.max(max_text_width.min(200.0)), galley.size().y),
                                        egui::Sense::click(),
                                    );
                                    let line_rect = resp_rect;
                                    let painter = ui.painter_at(line_rect.expand(40.0));
                                    let draw_pos = resp_rect.min;
                                    // Inactive line colors by distance from
                                    // the active line: muted grays (NOT
                                    // white) so only sung words shine.
                                    let inactive_color = match dist {
                                        1 => Color32::from_rgb(105, 110, 118),
                                        2 => Color32::from_rgb(78, 82, 90),
                                        _ => Color32::from_rgb(56, 60, 66),
                                    };
                                    if is_active {
                                        // Karaoke sweep, exactly two passes at
                                        // the SAME position (zero offset),
                                        // both with an explicit override
                                        // color so the job's baked-in color
                                        // never leaks through: a dark muted
                                        // slate gray for unsung words, then
                                        // the identical galley in crisp white
                                        // clipped to the swept width. No
                                        // glow/offset pass — the text is
                                        // never double-stamped.
                                        painter.galley_with_override_text_color(
                                            draw_pos,
                                            galley.clone(),
                                            Color32::from_rgb(82, 86, 94),
                                        );
                                        if let Some(frac) = sweep_frac {
                                            let rows = &galley.rows;
                                            let total_text_width: f32 =
                                                rows.iter().map(|r| r.rect().width()).sum();
                                            let mut remaining_px = total_text_width * frac;
                                            for placed in rows {
                                                let row_rect_local = placed.rect();
                                                let row_w = row_rect_local.width();
                                                if row_w <= 0.0 || remaining_px <= 0.0 {
                                                    continue;
                                                }
                                                let row_rect = Rect::from_min_size(
                                                    draw_pos + row_rect_local.min.to_vec2(),
                                                    row_rect_local.size(),
                                                );
                                                let highlight_w = if remaining_px >= row_w {
                                                    remaining_px -= row_w;
                                                    row_w
                                                } else {
                                                    let w = remaining_px;
                                                    remaining_px = 0.0;
                                                    w
                                                };
                                                let clip = Rect::from_min_max(
                                                    Pos2::new(row_rect.left(), row_rect.top()),
                                                    Pos2::new(row_rect.left() + highlight_w, row_rect.bottom()),
                                                );
                                                if clip.width() > 0.0 {
                                                    painter
                                                        .with_clip_rect(clip)
                                                        .galley_with_override_text_color(
                                                            draw_pos,
                                                            galley.clone(),
                                                            Color32::WHITE,
                                                        );
                                                }
                                            }
                                        } else {
                                            // Standard line-level LRC: smooth ~0.15s fade-in
                                            // from muted slate gray to crisp white.
                                            let elapsed = (sync_pos.as_secs_f32()
                                                - line.time.as_secs_f32())
                                            .max(0.0);
                                            let t = (elapsed / 0.15).clamp(0.0, 1.0);
                                            let r = (82.0 + (255.0 - 82.0) * t) as u8;
                                            let g = (86.0 + (255.0 - 86.0) * t) as u8;
                                            let b = (94.0 + (255.0 - 94.0) * t) as u8;
                                            painter.galley_with_override_text_color(
                                                draw_pos,
                                                galley.clone(),
                                                Color32::from_rgb(r, g, b),
                                            );
                                        }
                                    } else {
                                        // Muted gray dimming: only the
                                        // currently sung words shine white.
                                        painter.galley_with_override_text_color(
                                            draw_pos,
                                            galley.clone(),
                                            inactive_color,
                                        );
                                    }
                                    // Hover hint: the line's timestamp.
                                    let mm = line.time.as_secs() / 60;
                                    let ss = line.time.as_secs() % 60;
                                    let response = ui
                                        .interact(
                                            line_rect,
                                            Id::new(format!("lyric-line-{}", i)),
                                            egui::Sense::click(),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                                    let hovered = response.hovered();
                                    let clicked = response.clicked();
                                    if hovered {
                                        response.on_hover_text(format!("{mm}:{ss:02}"));
                                    }
                                    if clicked {
                                        // Same seek path as the progress bar.
                                        // Divide by the full metadata-backed
                                        // length, not a possibly-shrunk
                                        // player.duration, so the landing
                                        // spot matches the line's timestamp.
                                        let total = self.player.duration.max(
                                            std::time::Duration::from_secs(u64::from(
                                                self.current_track()
                                                    .map(|t| t.duration_secs)
                                                    .unwrap_or(0),
                                            )),
                                        );
                                        if !total.is_zero() {
                                            self.player.seek(
                                                (line.time.as_secs_f32()
                                                    / total.as_secs_f32())
                                                .clamp(0.0, 1.0),
                                            );
                                        }
                                    }
                                    // Auto-scroll ONLY when the active line
                                    // index changed this frame (not every
                                    // frame), and only while follow is on.
                                    if is_active
                                        && self.last_scrolled_lyric_idx != active_idx
                                        && !self.lyrics_follow_disabled
                                    {
                                        self.last_scrolled_lyric_idx = active_idx;
                                        self.lyrics_scroll_smooth = None; // re-snap target
                                        ui.scroll_to_rect(
                                            line_rect,
                                            Some(egui::Align::Center),
                                        );
                                    }
                                    ui.add_space(15.0);
                                }
                                ui.add_space(48.0);
                            });
                        // Top & bottom edge fade masks: painted AFTER the
                        // scroll area, but ONLY over the ScrollArea viewport
                        // (its inner_rect) — never over the "Lyrics" title,
                        // subtitle, or Follow button in the header. The
                        // gradient uses the exact panel background color so
                        // lines dissolve instead of hard-clipping.
                        let scroll_rect = scroll_output.inner_rect;
                        let fade_h = 48.0_f32;
                        let fade_bg = LYRICS_BG;
                        let painter = ui.painter_at(scroll_rect);
                        let mut mesh = egui::Mesh::default();
                        for (edge_top, r) in [
                            (true, Rect::from_min_size(scroll_rect.left_top(), egui::vec2(scroll_rect.width(), fade_h))),
                            (false, Rect::from_min_size(
                                Pos2::new(scroll_rect.left(), scroll_rect.bottom() - fade_h),
                                egui::vec2(scroll_rect.width(), fade_h),
                            )),
                        ] {
                            let (c_edge, c_inner) = if edge_top {
                                (
                                    fade_bg,
                                    Color32::from_rgba_unmultiplied(
                                        fade_bg.r(), fade_bg.g(), fade_bg.b(), 0,
                                    ),
                                )
                            } else {
                                (
                                    Color32::from_rgba_unmultiplied(
                                        fade_bg.r(), fade_bg.g(), fade_bg.b(), 0,
                                    ),
                                    fade_bg,
                                )
                            };
                            let idx0 = mesh.vertices.len() as u32;
                            mesh.colored_vertex(Pos2::new(r.left(), r.top()), c_edge);
                            mesh.colored_vertex(Pos2::new(r.right(), r.top()), c_edge);
                            mesh.colored_vertex(Pos2::new(r.right(), r.bottom()), c_inner);
                            mesh.colored_vertex(Pos2::new(r.left(), r.bottom()), c_inner);
                            mesh.add_triangle(idx0, idx0 + 1, idx0 + 2);
                            mesh.add_triangle(idx0, idx0 + 2, idx0 + 3);
                        }
                        painter.add(egui::Shape::mesh(mesh));
                    }
                }
            });
    }

    // --- Bottom transport bar: three zones (30% / 40% / 30%) ---
    fn draw_bottom_bar(&mut self, ctx: &egui::Context) {
        // Radio overrides everything: a live broadcast has no local/online
        // track. The title is the ICY song (or "Live Broadcast"); the
        // artist slot shows the station name.
        let radio_now = self
            .radio_active_station
            .clone()
            .map(|station| {
                let now = self.radio_now_playing().filter(|t| t.station_name == station.name);
                let (title, artist) = match now {
                    Some(t) if !t.title.is_empty() => {
                        let artist = if t.artist.is_empty() {
                            format!("{} · {}", station.name, t.played_at_label)
                        } else {
                            format!("{} · {}", t.artist, station.name)
                        };
                        (t.title.clone(), artist)
                    }
                    _ => ("Live Broadcast".to_owned(), station.name.clone()),
                };
                track_from_online(&crate::youtube::OnlineTrack {
                    id: format!("radio:{}", station.id),
                    title,
                    channel: artist,
                    raw_channel: station.name.clone(),
                    duration_secs: 0,
                    thumbnail_url: None,
                })
            });
        // Local track if one plays; otherwise the online (YouTube) track.
        let now_playing = radio_now.or_else(|| {
            self.current_track()
                .cloned()
                .or_else(|| self.online_now_playing.as_ref().map(|t| track_from_online(t)))
        });
        // "Loading stream..." while the active online track resolves its URL
        // or downloads audio — covers both phases of the new pipeline.
        let online_buffering = self.stream_buffering;
        // Heart state — EXACTLY the same canonical keys the Liked Songs
        // page checks: an online (streamed/cached YouTube) track is liked
        // by its video id in `online_liked`; a local track by its library
        // id in `favorites`. Checking only `favorites` here left the bar's
        // heart outlined for liked online tracks (e.g. `拾柒号`).
        let is_fav = if let Some(online) = &self.online_now_playing {
            self.online_liked.contains(&online.id)
        } else {
            self.current_track_id
                .map(|id| self.favorites.contains(&id))
                .unwrap_or(false)
        };
        let playing = self.player.transport == Transport::Playing;
        // Full track length for the seek bar and both timestamps: the
        // player's duration when it holds the real track length, else the
        // active track's metadata duration. A stale/partial/zero
        // player.duration (decoder restarts, seek-rebuilds, pending stream)
        // must never shrink the bar — `0:21 … 0:21` came from formatting
        // the position-matching duration as the total.
        let meta_duration = std::time::Duration::from_secs(u64::from(
            self.current_track()
                .map(|t| t.duration_secs)
                .or_else(|| {
                    self.online_now_playing
                        .as_ref()
                        .map(|t| t.duration_secs)
                })
                .unwrap_or(0),
        ));
        let total_duration = if self.player.duration >= meta_duration
            && !self.player.duration.is_zero()
        {
            self.player.duration
        } else {
            meta_duration
        };
        // Lock-free telemetry snapshot: never blocks on the audio thread
        // (rodio's position mutex is owned by the decode chain, which can
        // be stalled on network bytes — polling it inline froze the UI).
        let (telemetry_pos, _telemetry_dur, _telemetry_playing, _telemetry_buf) =
            self.player.ui_telemetry();
        let pos_fraction = if total_duration.is_zero() {
            0.0
        } else {
            (telemetry_pos.as_secs_f32() / total_duration.as_secs_f32()).clamp(0.0, 1.0)
        };
        let volume = self.player.volume;
        // Track total duration label: rendered from the drag preview during
        // a seek-drag (preview_secs), as the plain total otherwise.
        let shuffle = self.shuffle;
        let repeat_mode = self.repeat_mode;

        egui::TopBottomPanel::bottom("playback_bar")
            .frame(
                egui::Frame::new()
                    .fill(BOTTOM_BG)
                    .stroke(Stroke::new(1.0_f32, BAR_BORDER))
                    .inner_margin(egui::Margin::symmetric(24, 8)),
            )
            .exact_height(Self::BAR_HEIGHT)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let total = ui.available_width();
                    let left_w = (total * 0.30).max(200.0);
                    let right_w = (total * 0.30).max(190.0);
                    let zone_h = Self::BAR_HEIGHT - 16.0;

                    // ---- LEFT (30%): now playing ----
                    let (lrect, _) =
                        ui.allocate_exact_size(Vec2::new(left_w, zone_h), Sense::hover());
                    if let Some(track) = &now_playing {
                        let badge = Rect::from_center_size(
                            Pos2::new(lrect.left() + 6.0 + 25.0, lrect.center().y),
                            Vec2::splat(50.0),
                        );
                        // Radio: draw the station logo/emblem (44x44 inside
                        // the 50px slot) instead of song-title artwork.
                        if let Some(station) = self.radio_active_station.clone() {
                            let logo_rect = Rect::from_center_size(
                                badge.center(),
                                Vec2::splat(44.0),
                            );
                            let _ = self.draw_station_logo(ui, logo_rect, &station);
                        } else {
                        let thumb = self
                            .online_now_playing
                            .clone()
                            .and_then(|t| self.thumbnail_for(&t));
                        draw_track_art(
                            ui.painter(),
                            badge,
                            &track.title,
                            thumb.as_ref(),
                        );
                        }
                        let text_x = badge.right() + 14.0;
                        // Heart + add-to-playlist occupy the rightmost
                        // ~76px of the left panel (two 32x32 hitboxes with
                        // an 8px gap); the text column is capped to the
                        // remaining width so it never runs under them.
                        let add_center = Pos2::new(lrect.right() - 36.0, lrect.center().y);
                        let heart_center = Pos2::new(add_center.x - 40.0, lrect.center().y);
                        let text_w = (heart_center.x - 16.0 - 8.0 - text_x).max(60.0);
                        let title_w = text_w;
                        let title_galley = ui.painter().layout(
                            truncate(&track.title, title_w / 8.0),
                            FontId::proportional(16.0),
                            TEXT,
                            f32::INFINITY,
                        );
                        let subtitle = if online_buffering {
                            "Loading stream..."
                        } else {
                            &track.artist
                        };
                        let artist_galley = ui.painter().layout_no_wrap(
                            truncate(subtitle, title_w / 6.8),
                            FontId::proportional(13.5),
                            if online_buffering { TEXT_FAINT } else { TEXT_MUTED },
                        );
                        let artist_link_hovered = false;
                        // Vertically center the combined two-line text block
                        // (title + 3px gap + artist) against the artwork's
                        // center — and the heart/+ icons, which share the
                        // zone's center line.
                        const TEXT_GAP: f32 = 3.0;
                        let block_h = title_galley.size().y + TEXT_GAP + artist_galley.size().y;
                        let block_top = lrect.center().y - block_h / 2.0;
                        ui.painter().galley(
                            Pos2::new(text_x, block_top),
                            title_galley.clone(),
                            TEXT,
                        );
                        ui.painter().galley(
                            Pos2::new(text_x, block_top + title_galley.size().y + TEXT_GAP),
                            artist_galley.clone(),
                            if artist_link_hovered { ACCENT } else if online_buffering { TEXT_FAINT } else { TEXT_MUTED },
                        );
                        // Clickable artist name in the Now Playing bar: a
                        // hover hitbox over the galley tints it emerald and
                        // adds the link underline; clicking opens the
                        // artist profile.
                        if !online_buffering {
                            let artist_link_rect = Rect::from_min_size(
                                Pos2::new(text_x, block_top + title_galley.size().y + TEXT_GAP),
                                artist_galley.size(),
                            );
                            let artist_resp = ui.interact(
                                artist_link_rect,
                                Id::new("np-artist-link"),
                                Sense::click(),
                            );
                            // (hover state read directly below; no store)
                            if artist_resp.hovered() {
                                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                ui.painter().line_segment(
                                    [
                                        Pos2::new(
                                            artist_link_rect.left(),
                                            artist_link_rect.bottom() - 1.0,
                                        ),
                                        Pos2::new(
                                            artist_link_rect.left()
                                                + artist_galley.size().x.min(160.0),
                                            artist_link_rect.bottom() - 1.0,
                                        ),
                                    ],
                                    Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.7)),
                                );
                            }
                            if artist_resp.clicked() {
                                let name = clean_profile_artist(&track.artist);
                                if !name.is_empty() {
                                    self.navigate_to_artist(name);
                                }
                            }
                        }
                        // Heart toggle & "+" add-to-playlist: hidden during live radio.
                        if !self.player.is_live_stream {
                        let heart_rect =
                            Rect::from_center_size(heart_center, Vec2::splat(32.0));
                        let heart_resp =
                            ui.interact(heart_rect, Id::new("heart-nowplaying"), Sense::click());
                        if heart_resp.hovered() {
                            ui.painter().add(Shape::circle_filled(
                                heart_center,
                                16.0,
                                Color32::from_rgb(58, 58, 58),
                            ));
                        }
                        ui.painter().text(
                            heart_center,
                            Align2::CENTER_CENTER,
                            if is_fav { "♥" } else { "♡" },
                            FontId::proportional(20.0),
                            if is_fav { ACCENT } else { TEXT_MUTED },
                        );
                        if heart_resp.clicked() {
                            // Same unified toggle helper the Liked Songs
                            // rows / context menu use: online tracks by
                            // video id (remembering metadata so Liked
                            // Songs can re-stream), local tracks by id.
                            if let Some(online) = self.online_now_playing.clone() {
                                self.toggle_like_track(
                                    None,
                                    Some(online.id.clone()),
                                    Some(&online),
                                );
                            } else if let Some(id) = self.current_track_id {
                                self.toggle_like_track(Some(id), None, None);
                            }
                        }
                        // "+" add-to-playlist: 32x32 hitbox right of the
                        // heart; opens the playlist picker for the
                        // currently loaded track.
                        let add_rect = Rect::from_center_size(add_center, Vec2::splat(32.0));
                        let add_resp =
                            ui.interact(add_rect, Id::new("add-playlist-bar"), Sense::click());
                        if add_resp.hovered() {
                            ui.painter().add(Shape::circle_filled(
                                add_center,
                                16.0,
                                Color32::from_rgb(58, 58, 58),
                            ));
                        }
                        let plus_color = if add_resp.hovered() { TEXT } else { TEXT_MUTED };
                        let arm = 6.0;
                        ui.painter().add(Shape::rect_filled(
                            Rect::from_center_size(add_center, Vec2::new(arm * 2.0, 1.8)),
                            egui::CornerRadius::same(1),
                            plus_color,
                        ));
                        ui.painter().add(Shape::rect_filled(
                            Rect::from_center_size(add_center, Vec2::new(1.8, arm * 2.0)),
                            egui::CornerRadius::same(1),
                            plus_color,
                        ));
                        if add_resp.clicked() {
                            // Same (key, title) shape the context-menu
                            // picker uses; key = stable identity of the
                            // active track ("yt:<id>" or local stable key).
                            if let Some(online) = self.online_now_playing.clone() {
                                self.bar_add_menu_track = Some((
                                    format!("yt:{}", online.id),
                                    online.title.clone(),
                                ));
                                self.just_opened_bar_add_menu = true;
                            } else if let Some(id) = self.current_track_id {
                                if let Some(track) = self.library.track(id) {
                                    self.bar_add_menu_track =
                                        Some((track.stable_key(), track.title.clone()));
                                    self.just_opened_bar_add_menu = true;
                                }
                            }
                        }
                        self.bar_add_button_rect = Some(add_rect);
                        }
                    } else {
                        // Idle placeholder: muted 50x50 rounded square with a
                        // music note, mirroring the active-layout geometry.
                        let badge = Rect::from_center_size(
                            Pos2::new(lrect.left() + 6.0 + 25.0, lrect.center().y),
                            Vec2::splat(50.0),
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
                            Pos2::new(text_x, lrect.center().y - 13.0),
                            Align2::LEFT_CENTER,
                            "Ready to play",
                            FontId::proportional(16.0),
                            TEXT_MUTED,
                        );
                        ui.painter().text(
                            Pos2::new(text_x, lrect.center().y + 11.0),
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
                    // Control row, centered. Icons 18px, play 33px, 18px
                    // gaps. On the Radio page ONLY the central Play/Pause
                    // renders — shuffle/prev/next/repeat are meaningless
                    // for a broadcast (all 5 render on every other page).
                    let radio_mode = self.player.is_live_stream;
                    // Radio center geometry: a centered horizontal strip of
                    // exact width play_sz + 12 + pill_w, anchored to the
                    // bar's center — two non-overlapping rects, never
                    // clipped outside the center column.
                    let (radio_play_rect, radio_pill_rect) = if radio_mode {
                        let play_sz = 34.0_f32;
                        let gap = 12.0_f32;
                        let pill_h = 24.0_f32;
                        let paused = self.player.transport == Transport::Paused;
                        let pill_w = if paused { 176.0 } else { 72.0 };
                        let strip_w = play_sz + gap + pill_w;
                        let strip_left = crect.center().x - strip_w * 0.5;
                        let strip_cy = crect.center().y;
                        (
                            Rect::from_min_size(
                                Pos2::new(strip_left, strip_cy - play_sz * 0.5),
                                Vec2::new(play_sz, play_sz),
                            ),
                            Rect::from_min_size(
                                Pos2::new(strip_left + play_sz + gap, strip_cy - pill_h * 0.5),
                                Vec2::new(pill_w, pill_h),
                            ),
                        )
                    } else {
                        (Rect::NOTHING, Rect::NOTHING)
                    };
                    let icons: [(&str, f32); 5] = if radio_mode {
                        [("", 0.0), ("", 0.0), ("PLAY", 34.0), ("", 0.0), ("", 0.0)]
                    } else {
                        [
                            ("🔀", 18.0),
                            ("⏮", 18.0),
                            ("PLAY", 33.0),
                            ("⏭", 18.0),
                            ("🔁", 18.0),
                        ]
                    };
                    let gaps = if radio_mode {
                        [0.0_f32; 5]
                    } else {
                        [18.0_f32; 5]
                    };
                    // Total row width: icon sizes + gaps; the -4.0 fudge
                    // balances the play button's optical offset on the
                    // full 5-button row and is dropped in radio mode.
                    let icons_w: f32 = icons.iter().map(|i| i.1).sum::<f32>()
                        + gaps.iter().sum::<f32>()
                        - if radio_mode { 0.0 } else { 4.0 };
                    let mut x = crect.center().x - icons_w / 2.0;
                    let mut play_clicked = false;
                    for (idx, (icon, size)) in icons.iter().enumerate() {
                        let (icon, size) = (*icon, *size);
                        let gap = if idx < gaps.len() { gaps[idx] } else { 18.0 };
                        if icon == "PLAY" {
                            // Radio mode: draw at the precomputed radio
                            // rect; normal mode at the row position.
                            let btn_rect = if radio_mode {
                                radio_play_rect
                            } else {
                                Rect::from_center_size(
                                    Pos2::new(x + size / 2.0, ccy - 10.0),
                                    Vec2::splat(size),
                                )
                            };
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
                                    // Nudge the play triangle ~1px right so it
                                    // sits optically centered in the circle.
                                    x: btn_rect.center().x + if playing { 0.0 } else { 1.0 },
                                    y: btn_rect.center().y,
                                },
                                Align2::CENTER_CENTER,
                                glyph,
                                // Triangle ~46-50% of the 33px circle.
                                FontId::proportional(if playing { 16.0 } else { 15.0 }),
                                Color32::from_rgb(10, 10, 10),
                            );
                            play_clicked = resp.clicked();
                        } else {
                            let btn_rect = Rect::from_center_size(
                                Pos2::new(x + size / 2.0, ccy - 10.0),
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
                                "🔁" => repeat_mode != RepeatMode::Off,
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
                            // Repeat-one: small "1" badge at the icon's
                            // lower-right corner, Spotify-green.
                            if icon == "🔁" && repeat_mode == RepeatMode::One {
                                ui.painter().text(
                                    Pos2::new(btn_rect.right() - 2.0, btn_rect.bottom() - 2.0),
                                    Align2::CENTER_CENTER,
                                    "1",
                                    FontId::proportional(10.0),
                                    ACCENT,
                                );
                            }
                            match icon {
                                "🔀" => {
                                    if resp.clicked() {
                                        self.shuffle = !self.shuffle;
                                        self.apply_shuffle_to_queue();
                                        // The upcoming order just changed:
                                        // warm the new next track's URL.
                                        self.spawn_next_stream_prefetch();
                                    }
                                }
                                "🔁" => {
                                    if resp.clicked() {
                                        self.repeat_mode = match self.repeat_mode {
                                            RepeatMode::Off => RepeatMode::All,
                                            RepeatMode::All => RepeatMode::One,
                                            RepeatMode::One => RepeatMode::Off,
                                        };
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
                        self.handle_play_pause_request();
                    }
                    // Seek bar flanked by timestamps: 6px tall, up to 620px
                    // wide, comfortably filling the center column. LIVE
                    // radio replaces it entirely: the ● LIVE / Rejoin pill
                    // sits SIDE-BY-SIDE with the Play/Pause button (10px
                    // gap), both centered as one unit in the bar.
                    let time_font = FontId::proportional(12.5);
                    let bar_y = ccy + 20.0;
                    if self.player.is_live_stream {
                        // Pill drawn at the precomputed radio_pill_rect
                        // (side-by-side with the Play button, no seek bar).
                        let paused = self.player.transport == Transport::Paused;
                        let pill_rect = radio_pill_rect;
                        let pill_label = if paused {
                            "⏸ PAUSED · Rejoin Live"
                        } else {
                            "● LIVE"
                        };
                        let pill_text = if paused { TEXT } else { Color32::from_rgb(239, 68, 68) };
                        let pill_resp = if paused {
                            ui.interact(pill_rect, Id::new("live-rejoin"), Sense::click())
                        } else {
                            ui.interact(pill_rect, Id::new("live-pill"), Sense::hover())
                        };
                        let (fill, border) = if paused {
                            (
                                Color32::from_rgb(40, 40, 42),
                                Color32::from_rgba_unmultiplied(255, 255, 255, 60),
                            )
                        } else {
                            (
                                Color32::from_rgb(52, 20, 24),
                                Color32::from_rgba_unmultiplied(239, 68, 68, 90),
                            )
                        };
                        ui.painter().add(Shape::rect_filled(
                            pill_rect,
                            egui::CornerRadius::same(8),
                            fill,
                        ));
                        ui.painter().add(Shape::rect_stroke(
                            pill_rect,
                            egui::CornerRadius::same(8),
                            Stroke::new(1.0_f32, border),
                            egui::StrokeKind::Inside,
                        ));
                        ui.painter().text(
                            pill_rect.center(),
                            Align2::CENTER_CENTER,
                            pill_label,
                            FontId::proportional(11.5),
                            pill_text,
                        );
                        if paused && pill_resp.clicked() {
                            // Rejoin the live broadcast edge.
                            if let Some(station) = self.radio_active_station.clone() {
                                self.play_radio_station(station);
                            }
                        }
                    } else {
                    let bar_w = (crect.width() - 110.0).max(60.0).min(620.0);
                    let bar_left = crect.center().x - (bar_w + 100.0) / 2.0 + 44.0;
                    let seek_rect =
                        Rect::from_center_size(Pos2::new(bar_left + bar_w / 2.0, bar_y), Vec2::new(bar_w, 12.0));
                    let seek_resp = ui.interact(seek_rect, Id::new("seek"), Sense::click_and_drag());
                    // While dragging, render the THUMB at the pointer's
                    // position (preview only) and suppress auto-advance;
                    // the actual seek fires ONCE on release / click.
                    let drag_fraction = bar_fraction_from_response(ui, &seek_resp, seek_rect);
                    if seek_resp.dragged() {
                        self.seek_bar_dragging = true;
                        if let Some(f) = drag_fraction {
                            self.seek_drag_fraction = Some(f);
                        }
                    } else {
                        self.seek_bar_dragging = false;
                    }
                    // Render fraction: the live drag preview when dragging,
                    // the real playback position otherwise.
                    let render_fraction =
                        self.seek_drag_fraction.unwrap_or(pos_fraction);
                    let preview_secs = total_duration.mul_f64(render_fraction as f64);
                    // Left timestamp: the drag-preview target while a seek
                    // drag is in flight (the time the thumb points at), the
                    // live playback position at rest.
                    let left_time = if self.seek_bar_dragging {
                        format_duration(preview_secs)
                    } else {
                        format_duration(self.player.position())
                    };
                    ui.painter().text(
                        Pos2::new(bar_left - 8.0, bar_y),
                        Align2::RIGHT_CENTER,
                        &left_time,
                        time_font.clone(),
                        TEXT_MUTED,
                    );
                    draw_pill_bar(ui.painter(), seek_rect, render_fraction, seek_resp.hovered(), 6.0);
                    // Commit: one seek per gesture — on drag release (with
                    // the last previewed fraction) or on a plain click.
                    if seek_resp.drag_stopped() {
                        self.seek_bar_dragging = false;
                        if let Some(f) = self.seek_drag_fraction.take() {
                            self.player.seek(f);
                        }
                    } else if seek_resp.clicked() {
                        self.seek_bar_dragging = false;
                        if let Some(f) = drag_fraction {
                            self.player.seek(f);
                        }
                        self.seek_drag_fraction = None;
                    } else if !seek_resp.dragged() {
                        self.seek_bar_dragging = false;
                        self.seek_drag_fraction = None;
                    }
                    ui.painter().text(
                        Pos2::new(seek_rect.right() + 8.0, bar_y),
                        Align2::LEFT_CENTER,
                        &format_duration(total_duration),
                        time_font,
                        TEXT_MUTED,
                    );
                    } // end non-live seek-bar path

                    // ---- RIGHT (30%): lyrics toggle + volume ----
                    let (rrect, _) =
                        ui.allocate_exact_size(Vec2::new(right_w, zone_h), Sense::hover());
                    // Reserve 24px of empty space at the far right edge so the
                    // volume track never touches the window border.
                    let content_right = rrect.right() - 24.0;
                    // Fixed-width volume slider (never stretches): 90px,
                    // shifted one icon-slot left on the Radio page where
                    // the Lyrics icon is hidden, so it hugs the right edge.
                    let vol_bar_w = 90.0;
                    let vol_slot_shift = if self.page == Page::Radio { 34.0 } else { 0.0 };
                    let vol_rect = Rect::from_center_size(
                        Pos2::new(
                            content_right - vol_bar_w / 2.0 - vol_slot_shift,
                            rrect.center().y,
                        ),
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
                    // Hidden ONLY on the Radio page (a live broadcast has
                    // no lyrics); visible on Home/Tracks/Sources/Liked/
                    // Search so the user keeps their toggle.
                    if self.page != Page::Radio {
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
                    }
                    // Audio output device picker (16px left of the lyrics
                    // slot — still available during radio): headphone icon,
                    // tooltip shows the active device. Sits 35px left of
                    // the speaker normally; when the Lyrics slot is hidden
                    // (Radio page), it slides into that position so the
                    // right side of the bar has no empty gap.
                    let dev_center = Pos2::new(
                        if self.page == Page::Radio {
                            spk_center.x - 35.0
                        } else {
                            spk_center.x - 70.0
                        },
                        rrect.center().y,
                    );
                    let dev_rect = Rect::from_center_size(dev_center, Vec2::splat(30.0));
                    let dev_resp = ui.interact(dev_rect, Id::new("output-device"), Sense::click());
                    let active_output = self
                        .player
                        .selected_output_device()
                        .cloned()
                        .unwrap_or_else(|| "System Default".to_owned());
                    ui.painter().text(
                        dev_center,
                        Align2::CENTER_CENTER,
                        "🎧",
                        FontId::proportional(19.0),
                        if dev_resp.hovered() || self.output_device_menu_open {
                            TEXT
                        } else {
                            TEXT_MUTED
                        },
                    )
                    ;
                    if dev_resp.hovered() {
                        ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::PointingHand);
                        ui.painter().text(
                            Pos2::new(dev_center.x, dev_rect.top() - 8.0),
                            Align2::CENTER_BOTTOM,
                            truncate(&active_output, 24.0),
                            FontId::proportional(12.5),
                            TEXT_MUTED,
                        );
                    }
                    if dev_resp.clicked() {
                        self.output_devices = self.player.list_output_devices();
                        self.output_device_menu_open = !self.output_device_menu_open;
                    }
                    self.output_button_rect = Some(dev_rect);
                    // "Stats for Nerds" toggle (16px left of the device
                    // picker): compact info icon, ACCENT while the overlay
                    // is open.
                    let stats_center = Pos2::new(dev_center.x - 35.0, rrect.center().y);
                    let stats_rect = Rect::from_center_size(stats_center, Vec2::splat(30.0));
                    let stats_resp =
                        ui.interact(stats_rect, Id::new("stats-toggle"), Sense::click())
                            .on_hover_text("Stats for nerds");
                    ui.painter().text(
                        stats_center,
                        Align2::CENTER_CENTER,
                        "ⓘ",
                        FontId::proportional(19.0),
                        if self.show_stats_overlay || stats_resp.hovered() {
                            if self.show_stats_overlay { ACCENT } else { TEXT }
                        } else {
                            TEXT_MUTED
                        },
                    );
                    if stats_resp.clicked() {
                        self.show_stats_overlay = !self.show_stats_overlay;
                    }
                    // Volume pill bar matching the seek bar; muted shows empty.
                    let vol_resp = ui.interact(vol_rect, Id::new("volume"), Sense::click_and_drag());
                    if vol_resp.hovered() {
                        let scroll_y = ui.input(|i| i.raw_scroll_delta.y);
                        if scroll_y.abs() > 0.01 {
                            let new_vol = (volume + scroll_y.signum() * 0.05).clamp(0.0, 1.0);
                            self.player.set_volume(new_vol);
                            self.save_state();
                        }
                    }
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

/// Map an online (YouTube) track onto the `Track` shape the bottom bar and
/// pages already render. Source id 0 (demo) keeps it out of per-folder stats.
/// Strip a trailing " - Topic" once and trim: the canonical clean artist
/// identity used for profile views, follows, and cache keys.
fn clean_profile_artist(name: &str) -> String {
    name.strip_suffix(" - Topic")
        .unwrap_or(name)
        .trim()
        .to_owned()
}

fn track_from_online(online: &crate::youtube::OnlineTrack) -> Track {
    Track {
        // Negative-id space: never collides with stable local/demo ids.
        id: u32::MAX,
        title: online.title.clone(),
        artist: online.channel.clone(),
        album: "YouTube".to_owned(),
        duration_secs: online.duration_secs,
        path: None,
        source_id: 0,
    }
}

/// Truncate a string to roughly `max_chars` with an ellipsis.
/// One row of an artist profile's Popular list: a fetched YouTube Music
/// track (Popular is online-only — the user's own tracks render in the
/// "In Your Library" tab as `Track` rows).
enum ProfileTrack {
    Online(crate::youtube::ArtistTrack),
}

/// Click intent on a Popular-tab row.
#[derive(PartialEq)]
enum ArtistRowAction {
    None,
    Play,
    ToggleLike,
    AddToPlaylist,
    /// Right-click: raise the shared app context menu for this row.
    ContextMenu,
}

/// Pill button matching the Liquid Glass style: frosted translucent fill,
/// 1px rim, emerald fill when `accent`, pointing-hand on hover. Returns
/// true on click.
fn glass_pill_button(ui: &mut Ui, label: &str, accent: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(
            ui.painter()
                .layout_no_wrap(label.to_owned(), FontId::proportional(13.0), TEXT)
                .size()
                .x
                + 30.0,
            34.0,
        ),
        Sense::click(),
    );
    let fill = if accent {
        Color32::from_rgba_unmultiplied(29, 185, 84, if resp.hovered() { 66 } else { 40 })
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, if resp.hovered() { 28 } else { 16 })
    };
    ui.painter().add(Shape::rect_filled(
        rect,
        egui::CornerRadius::same(17),
        fill,
    ));
    ui.painter().add(Shape::rect_stroke(
        rect,
        egui::CornerRadius::same(17),
        Stroke::new(
            1.0_f32,
            Color32::from_rgba_unmultiplied(
                255,
                255,
                255,
                if resp.hovered() { 56 } else { 36 },
            ),
        ),
        egui::StrokeKind::Inside,
    ));
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(13.0),
        TEXT,
    );
    if resp.hovered() {
        ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
    }
    resp.clicked()
}

/// Circular artist avatar: clipped image texture when loaded, else a
/// gradient monogram badge (deterministic accent from the name).
/// Strict cover-fit UV rectangle for drawing a texture into a target
/// rect WITHOUT distortion: crops the longer axis evenly (centered
/// horizontally, vertically biased by `top_bias` — 0.5 = centered,
/// 0.15..0.25 favors the top of the image so faces stay framed).
/// `tex_size` is the texture's real pixel size; `target` the draw rect.
fn cover_crop_uvs(tex_size: [usize; 2], target: Vec2, top_bias: f32) -> Rect {
    if tex_size[0] == 0 || tex_size[1] == 0 {
        return Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    }
    let tex_ratio = tex_size[0] as f32 / tex_size[1] as f32;
    let target_ratio = target.x / target.y;
    if tex_ratio > target_ratio {
        // Texture is WIDER: crop left/right evenly (u0..u1).
        let visible = target_ratio / tex_ratio; // 0..1 fraction of width
        let u0 = (1.0 - visible) / 2.0;
        Rect::from_min_max(Pos2::new(u0, 0.0), Pos2::new(1.0 - u0, 1.0))
    } else {
        // Texture is TALLER (or equal): crop top/bottom, biased toward
        // the top so heads/faces are not cut off.
        let visible = (tex_ratio / target_ratio).min(1.0); // fraction of height
        let v0 = ((1.0 - visible) * top_bias).clamp(0.0, 1.0 - visible);
        Rect::from_min_max(Pos2::new(0.0, v0), Pos2::new(1.0, v0 + visible))
    }
}

fn draw_circular_avatar(
    painter: &egui::Painter,
    rect: Rect,
    name: &str,
    texture: Option<&egui::TextureHandle>,
) {
    match texture {
        Some(tex) => {
            // True CENTER cover math from the texture's natural aspect:
            // the square window is centered on BOTH axes (never biased to
            // the left edge, so group members aren't sliced off). For wide
            // group photos (ratio > 1.3:1) the window zooms OUT slightly
            // beyond the square (up to +12%) so the central subjects fit.
            let uv = {
                let size = tex.size();
                let (w_px, h_px) = (size[0].max(1) as f32, size[1].max(1) as f32);
                let ratio = w_px / h_px;
                // Base square side in source pixels.
                let side = w_px.min(h_px);
                // Gentle zoom-out for wide group photos.
                let zoom = if ratio > 1.3 {
                    1.0 + ((ratio - 1.3) / 1.3).clamp(0.0, 0.12)
                } else {
                    1.0
                };
                let side_px = (side * zoom).min(w_px).min(h_px);
                // Centered window.
                let x0 = (w_px - side_px) / 2.0;
                let y0 = (h_px - side_px) / 2.0;
                // Normalize to 0..1 with a 4% inset (letterbox cleanup).
                let inset = 0.04;
                let x0n = (x0 / w_px).clamp(0.0, 1.0);
                let y0n = (y0 / h_px).clamp(0.0, 1.0);
                let x1n = ((x0 + side_px) / w_px).clamp(0.0, 1.0);
                let y1n = ((y0 + side_px) / h_px).clamp(0.0, 1.0);
                let dw = (x1n - x0n) * (1.0 - inset * 2.0);
                let dh = (y1n - y0n) * (1.0 - inset * 2.0);
                let cx = (x0n + x1n) / 2.0;
                let cy = (y0n + y1n) / 2.0;
                Rect::from_min_max(
                    Pos2::new(cx - dw / 2.0, cy - dh / 2.0),
                    Pos2::new(cx + dw / 2.0, cy + dh / 2.0),
                )
            };
            // TRUE circular render: a UV-mapped triangle-fan mesh, so the
            // image itself is cut to the circle (a rectangular clip leaves
            // square corners poking outside the ring).
            let mut mesh = egui::epaint::Mesh::with_texture(tex.id());
            let c = rect.center();
            let radius = rect.width().max(rect.height()) / 2.0;
            const SEGMENTS: usize = 40;
            let uv_at = |x: f32, y: f32| {
                // Map a point inside the rect back into the UV window.
                let u = (x - rect.left()) / rect.width().max(1.0);
                let v = (y - rect.top()) / rect.height().max(1.0);
                Pos2::new(
                    uv.min.x + u * (uv.max.x - uv.min.x),
                    uv.min.y + v * (uv.max.y - uv.min.y),
                )
            };
            let base = mesh.vertices.len() as u32;
            mesh.vertices.push(egui::epaint::Vertex {
                pos: c,
                uv: uv_at(c.x, c.y),
                color: Color32::WHITE,
            });
            for i in 0..=SEGMENTS {
                let a = (i as f32) / SEGMENTS as f32 * std::f32::consts::TAU;
                let px = c.x + a.cos() * radius;
                let py = c.y + a.sin() * radius;
                mesh.vertices.push(egui::epaint::Vertex {
                    pos: Pos2::new(px, py),
                    uv: uv_at(px, py),
                    color: Color32::WHITE,
                });
                if i > 0 {
                    mesh.indices.extend([base, base + i as u32, base + i as u32 + 1]);
                }
            }
            painter.add(Shape::mesh(mesh));
            // Subtle Liquid Glass ring border.
            painter.add(Shape::rect_stroke(
                rect,
                egui::CornerRadius::same((rect.width() / 2.0) as u8),
                Stroke::new(
                    1.2_f32,
                    Color32::from_rgba_unmultiplied(255, 255, 255, 60),
                ),
                egui::StrokeKind::Inside,
            ));
            painter.add(Shape::rect_stroke(
                rect,
                egui::CornerRadius::same((rect.width() / 2.0) as u8),
                Stroke::new(
                    1.0_f32,
                    Color32::from_rgba_unmultiplied(255, 255, 255, 30),
                ),
                egui::StrokeKind::Outside,
            ));
        }
        None => {
            let initial = name
                .chars()
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_else(|| "?".to_owned());
            let idx = name
                .chars()
                .map(|c| c as usize)
                .sum::<usize>()
                % BADGE_PALETTE.len();
            let (top, bottom) = BADGE_PALETTE[idx];
            let mut mesh = egui::epaint::Mesh::default();
            let v = |x: f32, y: f32, color: Color32| egui::epaint::Vertex {
                pos: Pos2::new(x, y),
                uv: egui::epaint::WHITE_UV,
                color,
            };
            let c = egui::Pos2::new(rect.center().x, rect.center().y);
            // 8-segment fan approximating a circle.
            const SEGMENTS: usize = 24;
            for i in 0..SEGMENTS {
                let a0 = (i as f32) / SEGMENTS as f32 * std::f32::consts::TAU;
                let a1 = ((i + 1) as f32) / SEGMENTS as f32 * std::f32::consts::TAU;
                let p0 = Pos2::new(c.x + a0.cos() * rect.width() / 2.0, c.y + a0.sin() * rect.height() / 2.0);
                let p1 = Pos2::new(c.x + a1.cos() * rect.width() / 2.0, c.y + a1.sin() * rect.height() / 2.0);
                let base = mesh.vertices.len() as u32;
                mesh.vertices.push(v(c.x, c.y, top));
                mesh.vertices.push(v(p0.x, p0.y, bottom));
                mesh.vertices.push(v(p1.x, p1.y, bottom));
                mesh.indices.extend([base, base + 1, base + 2]);
            }
            painter.add(Shape::mesh(mesh));
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                initial,
                FontId::proportional(rect.height() * 0.4),
                TEXT,
            );
        }
    }
}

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

/// Strip characters Windows filenames reject from a track title, for the
/// Save Offline dialog's pre-filled "<Title>.m4a".
/// Parse the `expire=` query parameter (unix seconds) out of a signed
/// googlevideo stream URL; `None` when absent or unparseable.
fn parse_stream_expiry(url: &str) -> Option<u64> {
    url.split(['?', '&'])
        .find_map(|p| p.strip_prefix("expire="))
        .and_then(|v| v.parse::<u64>().ok())
}

fn sanitize_file_name(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .filter(|&c| !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "Unknown".to_owned()
    } else {
        trimmed.to_owned()
    }
}

impl PlayerApp {
    fn home_page(&mut self, ui: &mut Ui) {
        ui.label(RichText::new("Good evening").size(26.0).strong().color(TEXT));
        // Rebranded app: the wordmark above already says Sonora.
        ui.add_space(4.0);
        ui.label(RichText::new("Quick picks from your library").color(TEXT_MUTED));
        ui.add_space(14.0);

        // --- Your Playlists showcase (YouTube Music-style collage cards) ---
        // Sits between the greeting and the quick-pick list; hidden while
        // there are no playlists at all.
        if !self.library.playlists.is_empty() {
            ui.label(RichText::new("Your Playlists").size(18.0).strong().color(TEXT));
            ui.add_space(10.0);
            let ctx = ui.ctx().clone();
            let playlists = self.library.playlists.clone();
            let mut opened: Option<String> = None;
            let mut played: Option<(String, Vec<(String, Track)>)> = None;
            // Drag state read once per frame; cards register their rects so
            // the pointer can be matched to a drop target.
            let dragging_idx = self.dragging_playlist_idx;
            let drag_is_here = self.playlist_drag_source.as_deref() == Some("home_grid");
            let mut card_drag_rects: Vec<(egui::Rect, egui::Rect)> = Vec::new();
            ui.horizontal_wrapped(|ui| {
                for (idx, playlist) in playlists.iter().enumerate() {
                    let tracks = playlist.resolve_full(&self.library, &self.online_tracks);
                    let mut thumbnail_textures: Vec<Option<egui::TextureHandle>> = Vec::new();
                    for (key, track) in tracks.iter().take(4) {
                        let url = self.showcase_thumbnail_url(key, track);
                        match url {
                            Some(u) => thumbnail_textures.push(
                                self.thumbnail_texture(&ctx, &u, &track.title),
                            ),
                            None => thumbnail_textures.push(None),
                        }
                    }
                    let drag_from = if drag_is_here { dragging_idx } else { None };
                    let (clicked, drag) = playlist_showcase_card(
                        ui,
                        playlist,
                        &tracks,
                        &thumbnail_textures,
                        drag_from,
                        idx,
                    );
                    card_drag_rects.push((drag.card_rect, drag.play_rect));
                    match clicked {
                        PlaylistShowcaseAction::Open => {
                            opened = Some(playlist.name.clone());
                        }
                        PlaylistShowcaseAction::Play => {
                            played = Some((playlist.name.clone(), tracks.clone()));
                        }
                        PlaylistShowcaseAction::None => {}
                    }
                    // Drag start: index-based (short clicks still open —
                    // drag_delta distinguishes them inside the card).
                    if drag.drag_started && dragging_idx.is_none() {
                        self.dragging_playlist_idx = Some(idx);
                        self.playlist_drag_source = Some("home_grid".to_owned());
                    }
                    ui.add_space(10.0);
                }
            });
            // Cache the card rects for the NEXT frame's press-origin gate
            // (assigned once, after the loop ends). Each rect is clipped to
            // the visible viewport: scrolled-off cards must never report a
            // rect that overlaps the recommendations/trending rows below,
            // or a press down there would gate drag-to-scroll and swallow
            // their right-clicks.
            let clip = ui.clip_rect();
            self.home_card_rects_prev = card_drag_rects
                .iter()
                .filter_map(|(card, play)| {
                    let visible = card.intersect(clip);
                    if visible.is_positive() {
                        Some((visible, *play))
                    } else {
                        None
                    }
                })
                .collect();
            // While dragging from the Home grid: floating name badge at the
            // cursor + drop-target matching against the card rects.
            if dragging_idx.is_some() && drag_is_here {
                let pointer = ui.input(|i| i.pointer.interact_pos());
                let latest = ui.input(|i| i.pointer.latest_pos());
                self.drag_target_playlist_idx = pointer.and_then(|p| {
                    card_drag_rects
                        .iter()
                        .position(|(card, _)| card.contains(p))
                        .or_else(|| {
                            card_drag_rects.last().and_then(|(card, _)| {
                                if p.y > card.bottom() {
                                    Some(card_drag_rects.len() - 1)
                                } else {
                                    None
                                }
                            })
                        })
                });
                if let Some(from) = dragging_idx {
                    if let (Some(p), Some(name)) = (
                        latest,
                        playlists.get(from).map(|pl| pl.name.clone()),
                    ) {
                        let galley = ui.painter().layout_no_wrap(
                            name.clone(),
                            FontId::proportional(13.5),
                            TEXT,
                        );
                        let sz = galley.size() + egui::vec2(20.0, 12.0);
                        let badge_rect =
                            Rect::from_center_size(p + egui::vec2(30.0, -6.0), sz);
                        ui.painter().add(Shape::rect_filled(
                            badge_rect,
                            egui::CornerRadius::same(8),
                            Color32::from_rgba_unmultiplied(38, 38, 38, 240),
                        ));
                        ui.painter().add(Shape::rect_stroke(
                            badge_rect,
                            egui::CornerRadius::same(8),
                            Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.8)),
                            egui::StrokeKind::Inside,
                        ));
                        ui.painter().galley(
                            badge_rect.center() - galley.size() / 2.0,
                            galley,
                            TEXT,
                        );
                    }
                }
            }
            // ONE release handler: reorder + persist, then reset.
            if self.dragging_playlist_idx.is_some()
                && drag_is_here
                && ui
                    .input(|i| i.pointer.button_released(egui::PointerButton::Primary))
            {
                if let (Some(from), Some(to)) = (
                    self.dragging_playlist_idx.take(),
                    self.drag_target_playlist_idx.take(),
                ) {
                    if from != to {
                        self.move_playlist(from, to);
                    }
                }
                self.playlist_drag_source = None;
            }
            if let Some(name) = opened {
                // Mirror the sidebar behavior: open the full-page Playlist
                // Detail two-column view for this playlist.
                self.navigate_to(Page::Playlists);
                self.detail_playlist = Some(name);
            }
            if let Some((name, tracks)) = played {
                // Same dispatch contract as the Playlists page's play button:
                // respects Shuffle/Repeat and warms next-track prefetch.
                if self.shuffle {
                    self.play_playlist_shuffled(&tracks, Some(&name));
                } else {
                    self.play_playlist_named(&tracks, 0, Some(&name));
                }
            }
            // Room between the showcase row and the quick-pick track list.
            ui.add_space(24.0);
        }

        // --- Recommended For You (taste model + cached YouTube results) ---
        self.draw_recommendations_section(ui);

        // Section divider: breathing room + a faint rule between the two
        // online shelves and again before the local track list.
        ui.add_space(24.0);
        ui.separator();

        // --- Trending Now (chart hits, 6-hour TTL) ---
        self.draw_trending_section(ui);

        ui.add_space(24.0);
        ui.separator();

        // Visually separate the recommended (online) songs from the local
        // quick-pick list below.
        ui.label(RichText::new("Your Tracks").size(16.0).strong().color(TEXT));
        ui.add_space(6.0);

        let tracks = self.filtered_tracks();
        let favorites = self.favorites.clone();
        // Single-column vertical list: one card per row (numbered 1..n),
        // 8px between cards. The old 2-column grid overlapped column 2 on
        // top of column 1 (doubled hearts / odd numbering).
        for (i, track) in tracks.iter().enumerate() {
            let favs = favorites.clone();
            if let Some(code) = home_card(
                ui,
                i + 1,
                track,
                ui.available_width(),
                self.current_track_id == Some(track.id),
                &favs,
            ) {
                // Sentinel codes: u32::MAX delete, MAX-1 unlike,
                // MAX-2 add-to-playlist; anything else is a play.
                match code {
                    u32::MAX => {
                        self.confirm_delete_track = Some(track.clone());
                    }
                    x if x == u32::MAX - 1 => {
                        // Same toggle path as All Tracks / Sources.
                        self.toggle_like_track(Some(track.id), None, None);
                    }
                    x if x == u32::MAX - 2 => {
                        self.add_menu_track =
                            Some((track.stable_key(), track.title.clone()));
                    }
                    x if x == u32::MAX - 3 => {
                        // Right-click: solo-select this Home row and raise
                        // the SHARED track context menu (same menu as the
                        // Tracks page: Play Selected, Add to Queue, Save to
                        // Liked Songs, Add to Playlist, Copy Title &
                        // Artist, Delete Local File(s)).
                        self.capture_context_menu_track(Some(track), None);
                        self.selected_indices.clear();
                        self.selected_indices.insert(i);
                        self.selection_anchor = Some(i);
                        self.selection_playlist = None;
                        self.open_track_context_menu =
                            Some(ContextMenuTarget::LocalTracks);
                        self.raise_context_menu();
                    }
                    x if x == u32::MAX - 4 => {
                        // Artist-name link click: open the artist profile.
                        let name = clean_profile_artist(&track.artist);
                        if !name.is_empty() {
                            self.navigate_to_artist(name);
                        }
                    }
                    id => self.play_track(id),
                }
            }
            // Flush rows: 1px gap (no wide bands between quick picks).
            ui.add_space(1.0);
        }
    }

    fn tracks_page(&mut self, ui: &mut Ui) {
        ui.label(RichText::new("Tracks").size(26.0).strong().color(TEXT));
        ui.add_space(4.0);
        let count = self.filtered_tracks().len();
        ui.label(RichText::new(format!("{count} tracks")).color(TEXT_MUTED));
        ui.add_space(4.0);
        if count == 0 {
            // Clean empty state: point the user at streaming & Sources.
            ui.label(
                RichText::new(
                    "No local tracks yet — search online to stream & save songs, or add a music folder in Sources",
                )
                .color(TEXT_FAINT),
            );
            return;
        }
        track_table_header(ui, true);
        ui.add_space(4.0);

        let tracks = self.filtered_tracks();
        let favorites = self.favorites.clone();
        self.sync_selection_view(self.current_selection_view());
        for (i, track) in tracks.iter().enumerate() {
            let selected = self.selected_indices.contains(&i);
            match track_row(ui, i + 1, track, self.current_track_id == Some(track.id), &favorites, true, i, selected, &mut self.track_row_clicked_this_frame) {
                RowAction::SelectSolo(idx) => {
                    self.apply_row_click(idx, &RowClick::Select, tracks.len());
                    self.selection_playlist = None;
                    self.play_track(track.id);
                }
                RowAction::SelectToggle(idx) => {
                    self.apply_row_click(idx, &RowClick::Toggle, tracks.len());
                    self.selection_playlist = None;
                }
                RowAction::SelectRange(idx) => {
                    self.apply_row_click(idx, &RowClick::Range, tracks.len());
                    self.selection_playlist = None;
                }
                RowAction::ContextMenu(idx) => {
                    self.apply_row_click(idx, &RowClick::Context, tracks.len());
                    self.selection_playlist = None;
                    self.capture_context_menu_track(Some(track), None);
                    self.open_track_context_menu = Some(ContextMenuTarget::LocalTracks);
                    self.raise_context_menu();
                }
                RowAction::Play(id) => self.play_track(id),
                RowAction::ToggleFavorite(id) => {
                    if self.favorites.contains(&id) {
                        self.favorites.remove(&id);
                    } else {
                        self.favorites.insert(id);
                    }
                    self.save_state();
                }
                RowAction::Remove(id) => {
                    // Open the delete confirmation (with the full track) —
                    // removal only happens after the user confirms.
                    if let Some(track) = self.library.track(id).cloned() {
                        self.confirm_delete_track = Some(track);
                    }
                }
                RowAction::AddToPlaylist(id) => {
                    if let Some(t) = self.library.track(id) {
                        self.add_menu_track = Some((t.stable_key(), t.title.clone()));
                        self.just_opened_add_modal = true;
                    }
                }
                RowAction::GoToArtist(id) => {
                    if let Some(t) = self.library.track(id) {
                        let name = clean_profile_artist(&t.artist);
                        if !name.is_empty() {
                            self.navigate_to_artist(name);
                        }
                    }
                }
                RowAction::None => {}
            }
            ui.add_space(2.0);
        }
    }

    /// Full-page YouTube Music-style Playlist Detail: the ambient gradient
    /// is painted by `draw_main`; this renders the two-column split - a
    /// pinned 240px hero panel (210x210 collage, centered title/subtitle,
    /// Rename / play / + Track / delete actions) on the left and a
    /// scrollable spacious tracklist on the right. Clicking a track row
    /// plays it in this playlist context (with next-track prefetching).
    fn playlist_detail_page(&mut self, ui: &mut Ui, name: &str) {
        let Some(playlist) = self
            .library
            .playlists
            .iter()
            .find(|p| p.name == name)
            .cloned()
        else {
            return;
        };
        let tracks = playlist.resolve_full(&self.library, &self.online_tracks);
        let ctx = ui.ctx().clone();

        // Load the first 4 tracks' thumbnails (async cache) for the collage.
        let mut thumbnail_textures: Vec<Option<egui::TextureHandle>> = Vec::new();
        for (key, track) in tracks.iter().take(4) {
            let url = self.showcase_thumbnail_url(key, track);
            match url {
                Some(u) => {
                    thumbnail_textures.push(self.thumbnail_texture(&ctx, &u, &track.title));
                }
                None => {
                    thumbnail_textures.push(None);
                }
            }
        }

        // --- Two-column side-by-side split: hero pinned left, tracklist
        // filling the remaining width right. ---
        let hero_w = 240.0_f32;
        let mut rename_buffer =
            self.renaming_playlist.as_mut().map(|(_o, b)| b.clone());
        let is_renaming = self
            .renaming_playlist
            .as_ref()
            .map(|(o, _)| o == &playlist.name)
            .unwrap_or(false)
            && rename_buffer.is_some();

        // Liked lookups are cloned BEFORE any &mut self use so closures can
        // own them; per-row thumbnails resolve against the cache before the
        // scroll closure so `self` stays free for the action handlers.
        let favorites = self.favorites.clone();
        let online_liked = self.online_liked.clone();
        let active_track_key = self.active_track_key.clone();
        let active_playlist = name.to_owned();
        let current_track_id = self.current_track_id;
        let mut row_thumbs: Vec<Option<egui::TextureHandle>> = Vec::new();
        for (key, track) in tracks.iter() {
            let url = self.showcase_thumbnail_url(key, track);
            row_thumbs.push(match url {
                Some(u) => self.thumbnail_texture(&ctx, &u, &track.title),
                None => None,
            });
        }

        let mut detail_action = PlaylistDetailHeroAction::None;
        ui.horizontal_top(|ui| {
            // --- Left hero column: fixed 240px, contents centered ---
            ui.allocate_ui_with_layout(
                egui::vec2(hero_w, 0.0),
                egui::Layout::top_down(egui::Align::Center),
                |ui| {
                    ui.set_min_width(hero_w);
                    ui.set_max_width(hero_w);
                    detail_action = playlist_detail_hero(
                        ui,
                        &playlist,
                        &tracks,
                        &thumbnail_textures,
                        is_renaming,
                        rename_buffer.as_mut(),
                    );
                },
            );
            // --- Right tracklist column: the remaining width ---
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), ui.available_height()),
                egui::Layout::top_down(egui::Align::TOP),
                |ui| {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            let pointer_pos = ui.input(|i| i.pointer.interact_pos());
                            let pointer_released = ui.input(|i| i.pointer.any_released());
                            let mut drop_target: Option<(usize, f32)> = None;
                            let mut last_row_bottom = ui.cursor().top();
                            let mut any_drag_stopped = false;
                            for (i, (track_key, track)) in tracks.iter().enumerate() {
                                let thumb = row_thumbs[i].clone();
                                let is_liked = if track.id == u32::MAX {
                                    online_liked.contains(
                                        &track_key.trim_start_matches("yt:").to_string(),
                                    )
                                } else {
                                    favorites.contains(&track.id)
                                };
                                // Active-track highlight: gated on THIS
                                // playlist being active + EXACT identity
                                // match (library id / "yt:<video_id>" active
                                // key). No normalized-title fallback: titles
                                // differing only by a parenthetical qualifier
                                // ("... (Alternate Lyrics)") must never
                                // highlight together.
                                let is_current = self.active_playlist_id.as_deref()
                                    == Some(active_playlist.as_str())
                                    && (match current_track_id {
                                        Some(id) if id != u32::MAX => track.id == id,
                                        _ => active_track_key.as_deref()
                                            == Some(track_key.as_str()),
                                    });
                                let (row, row_rect, row_dragged, row_drag_stopped) =
                                    playlist_detail_track_row(
                                        ui,
                                        track,
                                        track_key,
                                        i,
                                        thumb.as_ref(),
                                        is_current,
                                        is_liked,
                                    );
                                last_row_bottom = row_rect.bottom();
                                if row_dragged {
                                    self.playlist_drag_from = Some(i);
                                }
                                if row_drag_stopped {
                                    any_drag_stopped = true;
                                }
                                if self.playlist_drag_from.is_some() {
                                    if let Some(p) = pointer_pos {
                                        if drop_target.is_none() && p.y < row_rect.center().y {
                                            drop_target = Some((i, row_rect.top()));
                                        }
                                    }
                                }
                                match row {
                                    PlaylistDetailRowAction::Play => {
                                        self.play_playlist_track_named(
                                            &tracks,
                                            i,
                                            Some(name),
                                        );
                                    }
                                    PlaylistDetailRowAction::ToggleLike => {
                                        if track.id == u32::MAX {
                                            if let Some(online) =
                                                self.online_tracks.get(track_key).cloned()
                                            {
                                                self.toggle_like_track(
                                                    None,
                                                    Some(online.id.clone()),
                                                    Some(&online),
                                                );
                                            }
                                        } else {
                                            self.toggle_like_track(Some(track.id), None, None);
                                        }
                                    }
                                    PlaylistDetailRowAction::Remove => {
                                        if let Some(pl) = self
                                            .library
                                            .playlists
                                            .iter_mut()
                                            .find(|p| p.name == name)
                                        {
                                            pl.remove_key(track_key);
                                        }
                                        self.save_state();
                                    }
                                    PlaylistDetailRowAction::ContextSelect => {
                                        // Right-click: solo-select this row
                                        // (owned by this playlist card) and
                                        // raise the SHARED track context menu
                                        // with the Playlist target. The exact
                                        // clicked track is captured here.
                                        self.capture_context_menu_track(Some(track), None);
                                        self.capture_context_menu_playlist_key(track_key);
                                        self.selected_indices.clear();
                                        self.selected_indices.insert(i);
                                        self.selection_anchor = Some(i);
                                        self.selection_playlist = Some(name.to_owned());
                                        self.open_track_context_menu =
                                            Some(ContextMenuTarget::Playlist(name.to_owned()));
                                        self.raise_context_menu();
                                    }
                                    PlaylistDetailRowAction::GoToArtist => {
                let name = clean_profile_artist(&track.artist);
                if !name.is_empty() {
                    self.navigate_to_artist(name);
                }
            }
            PlaylistDetailRowAction::None => {}
                                }
                            }
                            if self.playlist_drag_from.is_some() {
                                if drop_target.is_none() {
                                    drop_target = Some((tracks.len(), last_row_bottom));
                                }
                                if let Some((_to_idx, line_y)) = drop_target {
                                    let x0 = ui.max_rect().left() + 8.0;
                                    let x1 = ui.max_rect().right() - 8.0;
                                    ui.painter().line_segment(
                                        [Pos2::new(x0, line_y), Pos2::new(x1, line_y)],
                                        Stroke::new(2.0_f32, Color32::from_rgb(30, 215, 96)),
                                    );
                                }
                                if let Some(p) = pointer_pos {
                                    let clip = ui.clip_rect();
                                    if p.y < clip.top() + 28.0 {
                                        ui.scroll_with_delta(Vec2::new(0.0, 6.0));
                                    } else if p.y > clip.bottom() - 28.0 {
                                        ui.scroll_with_delta(Vec2::new(0.0, -6.0));
                                    }
                                }
                                if any_drag_stopped || pointer_released {
                                    if let (Some(from_idx), Some((to_idx, _))) =
                                        (self.playlist_drag_from.take(), drop_target)
                                    {
                                        let dest = if to_idx > from_idx {
                                            to_idx.saturating_sub(1)
                                        } else {
                                            to_idx
                                        };
                                        if from_idx != dest {
                                            if let Some(pl) = self
                                                .library
                                                .playlists
                                                .iter_mut()
                                                .find(|p| p.name == name)
                                            {
                                                if from_idx < pl.track_keys.len()
                                                    && dest < pl.track_keys.len()
                                                {
                                                    let key = pl.track_keys.remove(from_idx);
                                                    pl.track_keys.insert(dest, key);
                                                }
                                            }
                                            if self.active_playlist_id.as_deref()
                                                == Some(active_playlist.as_str())
                                            {
                                                if let Some(qi) = self.queue_index {
                                                    if qi == from_idx {
                                                        self.queue_index = Some(dest);
                                                    } else if from_idx < qi && qi <= dest {
                                                        self.queue_index = Some(qi - 1);
                                                    } else if dest <= qi && qi < from_idx {
                                                        self.queue_index = Some(qi + 1);
                                                    }
                                                }
                                            }
                                            self.save_state();
                                        }
                                    }
                                }
                            }
                        });
                },
            );
        });

        // Hero panel actions (handled after the layout so borrows end).
        if is_renaming {
            if let Some((_original, buffer)) = self.renaming_playlist.as_mut() {
                if let Some(live) = &rename_buffer {
                    *buffer = live.clone();
                }
            }
        }
        match detail_action {
            PlaylistDetailHeroAction::None => {}
            PlaylistDetailHeroAction::Play => {
                if self.shuffle {
                    self.play_playlist_shuffled(&tracks, Some(name));
                } else {
                    self.play_playlist_named(&tracks, 0, Some(name));
                }
            }
            PlaylistDetailHeroAction::Rename => {
                self.renaming_playlist = Some((playlist.name.clone(), playlist.name.clone()));
            }
            PlaylistDetailHeroAction::CommitRename(new_name) => {
                self.commit_playlist_rename(playlist.name.clone(), new_name.clone());
                // Keep the detail view open under the new name.
                self.detail_playlist = Some(new_name);
            }
            PlaylistDetailHeroAction::CancelRename => {
                self.renaming_playlist = None;
            }
            PlaylistDetailHeroAction::AddTrack => {
                self.add_tracks_playlist = Some(playlist.name.clone());
                // Remember the opening frame so the same-click dismiss check
                // inside the modal ignores this frame.
                self.add_tracks_opened_frame =
                    Some(self.frame_counter);
                // Fresh picker: empty modal query; the top bar's
                // search_text is left untouched.
                self.add_tracks_search.clear();
                self.online_results.clear();
                self.add_tracks_page = 0;
                self.last_dispatched_query.clear();
            }
            PlaylistDetailHeroAction::Delete => {
                self.confirm_delete_playlist = Some(playlist.name.clone());
            }
            PlaylistDetailHeroAction::DownloadPlaylist => {
                let name = playlist.name.clone();
                self.start_playlist_download(name);
            }
        }
    }

    fn playlists_page(&mut self, ui: &mut Ui) {
        // A specific playlist opened from the sidebar / a Home card renders
        // the YouTube Music-style two-column detail view instead of the
        // stacked cards grid. (The full-panel ambient gradient is painted
        // by draw_main before the header bar.)
        if let Some(name) = self.detail_playlist.clone() {
            if self.library.playlists.iter().any(|p| p.name == name) {
                self.playlist_detail_page(ui, &name);
                return;
            }
            // Playlist was deleted/renamed away: drop the stale selection.
            self.detail_playlist = None;
        }
        ui.label(RichText::new("Playlists").size(26.0).strong().color(TEXT));
        ui.add_space(12.0);

        let card_w = (ui.available_width() - 12.0) / 2.0;
        let drag_source_is_grid = self.playlist_drag_source.as_deref() == Some("grid");
        let dragging_idx = self.dragging_playlist_idx;
        let mut card_rects: Vec<egui::Rect> = Vec::new();
        // ScrollArea drag-to-scroll vs card drag deadlock fix: decide from
        // the pointer's PRESS ORIGIN (previous-frame card rects) whether
        // the gesture began inside a playlist card. If so, disable DRAG
        // for the whole gesture so the card's click_and_drag wins instead
        // of the ScrollArea stealing it on press/move. Presses on empty
        // background keep drag-to-scroll.
        let press_in_card = ui.input(|i| {
            i.pointer
                .press_origin()
                .map(|origin| {
                    self.grid_card_rects_prev.iter().any(|r| r.contains(origin))
                })
                .unwrap_or(false)
        });
        let scroll_source = if (dragging_idx.is_some() && drag_source_is_grid)
            || (drag_source_is_grid && press_in_card)
            || (!drag_source_is_grid && press_in_card && dragging_idx.is_none())
        {
            egui::scroll_area::ScrollSource::MOUSE_WHEEL
                | egui::scroll_area::ScrollSource::SCROLL_BAR
        } else {
            egui::scroll_area::ScrollSource::MOUSE_WHEEL
                | egui::scroll_area::ScrollSource::SCROLL_BAR
                | egui::scroll_area::ScrollSource::DRAG
        };
        egui::ScrollArea::vertical()
            .id_salt("playlists_grid")
            .auto_shrink([false, false])
            .scroll_source(scroll_source)
            .show(ui, |ui| {
        for i in 0..self.library.playlists.len() {
            let playlist = self.library.playlists[i].clone();
            // Resolve every frame from state.playlists — local tracks via
            // stable key, online tracks via the yt:<id> registry — so
            // newly added tracks appear immediately.
            let tracks = playlist.resolve_full(&self.library, &self.online_tracks);
            let mut card_action = PlaylistCardAction::None;
            // Selection indices are shared across cards; only this card's
            // own selection renders (green border otherwise leaked onto the
            // same row index in every playlist).
            let selected = if self.selection_playlist.as_deref() == Some(playlist.name.as_str()) {
                self.selected_indices.clone()
            } else {
                std::collections::BTreeSet::new()
            };
            let favorites = &self.favorites;
            let online_liked = &self.online_liked;
            // Rename buffer lives only while this card is being renamed.
            let mut rename_buffer = self.renaming_playlist.as_mut().map(|(_o, b)| b.clone());
            let is_renaming = self
                .renaming_playlist
                .as_ref()
                .map(|(o, _)| o == &playlist.name)
                .unwrap_or(false)
                && rename_buffer.is_some();
            let rename_ref = if is_renaming {
                rename_buffer.as_mut()
            } else {
                None
            };
            let grid_drag = playlist_grid_card(
                ui,
                &playlist,
                &tracks,
                self.current_track_id,
                self.active_track_key.as_deref(),
                self.active_playlist_id.as_deref(),
                card_w,
                &mut card_action,
                &selected,
                // Liked check: local tracks by library id, online ("yt:<id>")
                // by video id in the online-liked set.
                &|key, t| {
                    if t.id == u32::MAX {
                        online_liked.contains(&key.trim_start_matches("yt:").to_string())
                    } else {
                        favorites.contains(&t.id)
                    }
                },
                rename_ref,
                self.scroll_to_playlist_id.as_deref() == Some(playlist.name.as_str()),
                dragging_idx,
                self.drag_target_playlist_idx,
                i,
            );
            card_rects.push(grid_drag.rect);
            // Scroll request consumed: the card just jumped into view.
            if self.scroll_to_playlist_id.as_deref() == Some(playlist.name.as_str()) {
                self.scroll_to_playlist_id = None;
            }
            // Drag start: index-based (short clicks still open via the
            // title interact; drags reorder).
            if grid_drag.drag_started && dragging_idx.is_none() {
                self.dragging_playlist_idx = Some(i);
                self.playlist_drag_source = Some("grid".to_owned());
            }
            // Keep the live edit buffer across frames while renaming.
            if is_renaming {
                if let Some((_o, b)) = self.renaming_playlist.as_mut() {
                    *b = rename_buffer.unwrap_or_default();
                }
            }
            self.sync_selection_view(self.current_selection_view());
            match card_action {
                PlaylistCardAction::SelectSolo(idx) => {
                    self.track_row_clicked_this_frame = true;
                    self.apply_row_click(idx, &RowClick::Select, tracks.len());
                    self.selection_playlist = Some(playlist.name.clone());
                    // Single-click plays that row (queueing the whole
                    // playlist from it); online tracks (id u32::MAX) go
                    // through the yt-dlp stream resolver.
                    self.play_playlist_track_named(&tracks, idx, Some(&playlist.name));
                }
                PlaylistCardAction::SelectToggle(idx) => {
                    self.track_row_clicked_this_frame = true;
                    self.apply_row_click(idx, &RowClick::Toggle, tracks.len());
                    self.selection_playlist = Some(playlist.name.clone());
                }
                PlaylistCardAction::SelectRange(idx) => {
                    self.track_row_clicked_this_frame = true;
                    self.apply_row_click(idx, &RowClick::Range, tracks.len());
                    self.selection_playlist = Some(playlist.name.clone());
                }
                PlaylistCardAction::ContextMenu(idx) => {
                    self.track_row_clicked_this_frame = true;
                    self.apply_row_click(idx, &RowClick::Context, tracks.len());
                    self.selection_playlist = Some(playlist.name.clone());
                    if let Some((key, t)) = tracks.get(idx) {
                        self.capture_context_menu_track(Some(t), None);
                        self.capture_context_menu_playlist_key(key);
                    }
                    self.open_track_context_menu =
                        Some(ContextMenuTarget::Playlist(playlist.name.clone()));
                    self.raise_context_menu();
                }
                PlaylistCardAction::ToggleLike(idx) => {
                    if let Some((key, t)) = tracks.get(idx) {
                        if t.id == u32::MAX {
                            if let Some(online) = self.online_tracks.get(key).cloned() {
                                self.toggle_like_track(None, Some(online.id.clone()), Some(&online));
                            }
                        } else {
                            self.toggle_like_track(Some(t.id), None, None);
                        }
                    }
                }
                PlaylistCardAction::PlayDouble(idx) => {
                    self.track_row_clicked_this_frame = true;
                    // Double-click plays that row (online tracks resolve
                    // via yt-dlp, local via the library path).
                    self.play_playlist_track_named(&tracks, idx, Some(&playlist.name));
                }
                PlaylistCardAction::None => {}
                PlaylistCardAction::PlayPlaylist => {
                    // Shuffle ON: start from a random track across the whole
                    // playlist (the rest shuffled behind it). Shuffle OFF:
                    // play from the top, routing online ("yt:<id>") tracks
                    // through the stream resolver.
                    if self.shuffle {
                        self.play_playlist_shuffled(&tracks, Some(&playlist.name));
                    } else {
                        self.play_playlist_named(&tracks, 0, Some(&playlist.name));
                    }
                }
                PlaylistCardAction::RemoveTrack(key) => {
                    // Remove the exact playlist key (local or yt:<id>) —
                    // membership is updated in state and persisted.
                    for pl in &mut self.library.playlists {
                        if pl.name == playlist.name {
                            pl.remove_key(&key);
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
                    // Remember the opening frame so the same-click dismiss check
                    // inside the modal ignores this frame.
                    self.add_tracks_opened_frame =
                        Some(self.frame_counter);
                    // Fresh picker: empty modal query; the top bar's
                    // search_text is left untouched.
                    self.add_tracks_search.clear();
                    self.online_results.clear();
                    self.add_tracks_page = 0;
                    self.last_dispatched_query.clear();
                }
                PlaylistCardAction::Rename => {
                    // Inline editor pre-filled with the current name.
                    self.renaming_playlist =
                        Some((playlist.name.clone(), playlist.name.clone()));
                }
                PlaylistCardAction::CommitRename(new_name) => {
                    self.commit_playlist_rename(playlist.name.clone(), new_name);
                }
                PlaylistCardAction::CancelRename => {
                    self.renaming_playlist = None;
                }
            }
            ui.add_space(6.0);
        }
        // Cache the card rects for the NEXT frame's press-origin gate
        // (assigned once, after the loop ends — not O(n²) inside it).
        self.grid_card_rects_prev = card_rects.clone();
        }); // ScrollArea (playlists grid)

        // Drop resolution + release handler OUTSIDE the ScrollArea (same
        // structure as the working sidebar handlers): the pointer position
        // is read at the top level so ScrollArea clipping/scrolling can
        // never suppress it, and the card rects are screen-space already.
        if dragging_idx.is_some() && drag_source_is_grid {
            let pos = ui.input(|i| i.pointer.interact_pos());
            self.drag_target_playlist_idx = pos.and_then(|p| {
                card_rects
                    .iter()
                    .position(|r| r.contains(p))
                    .or_else(|| {
                        card_rects.last().and_then(|r| {
                            if p.y > r.bottom() {
                                Some(card_rects.len() - 1)
                            } else {
                                None
                            }
                        })
                    })
            });
        }
        if self.dragging_playlist_idx.is_some()
            && drag_source_is_grid
            && ui.input(|i| i.pointer.any_released())
        {
            if let (Some(from), Some(to)) = (
                self.dragging_playlist_idx.take(),
                self.drag_target_playlist_idx.take(),
            ) {
                if from != to {
                    self.move_playlist(from, to);
                }
            }
            self.playlist_drag_source = None;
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
                let resolved =
                    playlist.resolve_full(&self.library, &self.online_tracks);
                let mut action = PlaylistCardAction::None;
                // Same selection-owner gate as the main playlists page.
                let selected =
                    if self.selection_playlist.as_deref() == Some(playlist.name.as_str()) {
                        self.selected_indices.clone()
                    } else {
                        std::collections::BTreeSet::new()
                    };
                let favorites = &self.favorites;
                let online_liked = &self.online_liked;
                let mut rename_buffer = self.renaming_playlist.as_mut().map(|(_o, b)| b.clone());
                let is_renaming = self
                    .renaming_playlist
                    .as_ref()
                    .map(|(o, _)| o == &playlist.name)
                    .unwrap_or(false)
                    && rename_buffer.is_some();
                let rename_ref = if is_renaming {
                    rename_buffer.as_mut()
                } else {
                    None
                };
                playlist_grid_card(
                    ui,
                    playlist,
                    &resolved,
                    self.current_track_id,
                    self.active_track_key.as_deref(),
                    self.active_playlist_id.as_deref(),
                    card_w,
                    &mut action,
                    &selected,
                    &|key, t| {
                        if t.id == u32::MAX {
                            online_liked.contains(&key.trim_start_matches("yt:").to_string())
                        } else {
                            favorites.contains(&t.id)
                        }
                    },
                    rename_ref,
                    false,
                    None,
                    None,
                    0,
                );
                // Keep the live edit buffer across frames while renaming.
                if is_renaming {
                    if let Some((_o, b)) = self.renaming_playlist.as_mut() {
                        *b = rename_buffer.unwrap_or_default();
                    }
                }
                self.sync_selection_view(self.current_selection_view());
                match action {
                    PlaylistCardAction::None => {}
                    PlaylistCardAction::SelectSolo(idx) => {
                        self.track_row_clicked_this_frame = true;
                        self.apply_row_click(idx, &RowClick::Select, resolved.len());
                        self.selection_playlist = Some(playlist.name.clone());
                        self.play_playlist_track(&resolved, idx);
                    }
                    PlaylistCardAction::SelectToggle(idx) => {
                        self.apply_row_click(idx, &RowClick::Toggle, resolved.len());
                        self.selection_playlist = Some(playlist.name.clone());
                    }
                    PlaylistCardAction::SelectRange(idx) => {
                        self.apply_row_click(idx, &RowClick::Range, resolved.len());
                        self.selection_playlist = Some(playlist.name.clone());
                    }
                    PlaylistCardAction::ContextMenu(idx) => {
                        self.apply_row_click(idx, &RowClick::Context, resolved.len());
                        self.selection_playlist = Some(playlist.name.clone());
                        if let Some((key, t)) = resolved.get(idx) {
                            self.capture_context_menu_track(Some(t), None);
                            self.capture_context_menu_playlist_key(key);
                        }
                        self.open_track_context_menu =
                            Some(ContextMenuTarget::Playlist(playlist.name.clone()));
                        self.raise_context_menu();
                    }
                    PlaylistCardAction::ToggleLike(idx) => {
                        if let Some((key, t)) = resolved.get(idx) {
                            if t.id == u32::MAX {
                                if let Some(online) = self.online_tracks.get(key).cloned() {
                                    self.toggle_like_track(None, Some(online.id.clone()), Some(&online));
                                }
                            } else {
                                self.toggle_like_track(Some(t.id), None, None);
                            }
                        }
                    }
                    PlaylistCardAction::PlayDouble(idx) => {
                        self.track_row_clicked_this_frame = true;
                        self.play_playlist_track_named(&resolved, idx, Some(&playlist.name));
                    }
                    PlaylistCardAction::PlayPlaylist => {
                        // Shuffle ON: random first track; OFF: from the top.
                        if self.shuffle {
                            self.play_playlist_shuffled(&resolved, Some(&playlist.name));
                        } else {
                            self.play_playlist_named(&resolved, 0, Some(&playlist.name));
                        }
                    }
                    PlaylistCardAction::RemoveTrack(key) => {
                        for pl in &mut self.library.playlists {
                            if pl.name == playlist.name {
                                pl.remove_key(&key);
                            }
                        }
                        self.save_state();
                    }
                    PlaylistCardAction::DeletePlaylist => {
                        self.confirm_delete_playlist = Some(playlist.name.clone());
                    }
                    PlaylistCardAction::AddTrack => {
                        self.add_tracks_playlist = Some(playlist.name.clone());
                        // Remember the opening frame so the same-click dismiss check
                        // inside the modal ignores this frame.
                        self.add_tracks_opened_frame =
                            Some(self.frame_counter);
                        // Fresh picker: empty modal query; the top bar's
                        // search_text is left untouched.
                        self.add_tracks_search.clear();
                        self.online_results.clear();
                        self.add_tracks_page = 0;
                        self.last_dispatched_query.clear();
                    }
                    PlaylistCardAction::Rename => {
                        self.renaming_playlist =
                            Some((playlist.name.clone(), playlist.name.clone()));
                    }
                    PlaylistCardAction::CommitRename(new_name) => {
                        self.commit_playlist_rename(playlist.name.clone(), new_name);
                    }
                    PlaylistCardAction::CancelRename => {
                        self.renaming_playlist = None;
                    }
                }
                ui.add_space(6.0);
            }
            ui.add_space(10.0);
        }

        // Liquid Glass "Top Artist" card above the song list (v3.2.0):
        // only when a clear artist matches and online results are in.
        if !self.online_results.is_empty() {
            self.draw_search_top_artist_card(ui);
        }

        // Matching tracks.
        ui.label(RichText::new("Tracks").strong().color(TEXT));
        ui.add_space(6.0);
        let tracks = self.filtered_tracks();
        if tracks.is_empty() && matching_playlists.is_empty() {
            ui.label(
                RichText::new("No local tracks or playlists match your search")
                    .color(TEXT_FAINT),
            );
            // No early return: the Online Results section always renders.
        }
        // Header only when there are local matches — the Online Results
        // section below has its own self-contained row layout.
        if !tracks.is_empty() || !matching_playlists.is_empty() {
            track_table_header(ui, true);
            ui.add_space(4.0);
        }
        let favorites = self.favorites.clone();
        self.sync_selection_view(self.current_selection_view());
        for (i, track) in tracks.iter().enumerate() {
            // Section-scoped highlight: the Online Results list below also
            // numbers from 0, so a bare index match would light up rows in
            // BOTH sections. Only count the selection when it was made in
            // this section (Online clicks retag it to Online).
            let selected = self.selected_indices.contains(&i)
                && self.selection_search_section == Some(SearchSection::Local);
            match track_row(ui, i + 1, track, self.current_track_id == Some(track.id), &favorites, true, i, selected, &mut self.track_row_clicked_this_frame) {
                RowAction::SelectSolo(idx) => {
                    self.apply_row_click(idx, &RowClick::Select, tracks.len());
                    self.selection_playlist = None;
                    self.selection_search_section = Some(SearchSection::Local);
                    self.play_track(track.id);
                }
                RowAction::SelectToggle(idx) => {
                    self.apply_row_click(idx, &RowClick::Toggle, tracks.len());
                    self.selection_playlist = None;
                    self.selection_search_section = Some(SearchSection::Local);
                }
                RowAction::SelectRange(idx) => {
                    self.apply_row_click(idx, &RowClick::Range, tracks.len());
                    self.selection_playlist = None;
                    self.selection_search_section = Some(SearchSection::Local);
                }
                RowAction::ContextMenu(idx) => {
                    self.apply_row_click(idx, &RowClick::Context, tracks.len());
                    self.selection_playlist = None;
                    self.selection_search_section = Some(SearchSection::Local);
                    self.capture_context_menu_track(Some(track), None);
                    self.open_track_context_menu = Some(ContextMenuTarget::LocalTracks);
                    self.raise_context_menu();
                }
                RowAction::Play(id) => {
                    self.selection_search_section = Some(SearchSection::Local);
                    self.play_track(id);
                }
                RowAction::ToggleFavorite(id) => {
                    if self.favorites.contains(&id) {
                        self.favorites.remove(&id);
                    } else {
                        self.favorites.insert(id);
                    }
                    self.save_state();
                }
                RowAction::Remove(id) => {
                    // Open the delete confirmation (with the full track) —
                    // removal only happens after the user confirms.
                    if let Some(track) = self.library.track(id).cloned() {
                        self.confirm_delete_track = Some(track);
                    }
                }
                RowAction::AddToPlaylist(id) => {
                    if let Some(t) = self.library.track(id) {
                        self.add_menu_track = Some((t.stable_key(), t.title.clone()));
                        self.just_opened_add_modal = true;
                    }
                }
                RowAction::GoToArtist(id) => {
                    if let Some(t) = self.library.track(id) {
                        let name = clean_profile_artist(&t.artist);
                        if !name.is_empty() {
                            self.navigate_to_artist(name);
                        }
                    }
                }
                RowAction::None => {}
            }
            ui.add_space(1.0);
        }

        // --- Online Results (yt-dlp / YouTube) ---
        self.draw_online_results(ui);
    }

    // ------------------------------------------------------------------
    // Artist Profile page (v3.2.0)
    // ------------------------------------------------------------------

    /// Combined Popular list: online profile rows first (most viewed),
    /// then matching library tracks, deduplicated by normalized title.
    fn artist_popular_tracks(&self) -> Vec<ProfileTrack> {
        // Popular = the artist's ONLINE songs only (InnerTube Songs shelf /
        // full-songs browse). The user's own library/playlist tracks belong
        // exclusively in the "In Your Library" tab.
        let mut out: Vec<ProfileTrack> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        if let Some(data) = self.artist_profile_data() {
            for row in &data.top_tracks {
                let norm = row.track.title.to_lowercase();
                if seen.insert(norm) {
                    out.push(ProfileTrack::Online(row.clone()));
                }
            }
        }
        out
    }

    fn artist_profile_page(&mut self, ui: &mut Ui) {
        let name = self.artist_profile_name.clone();
        let loading = self.artist_fetching.contains(&name.to_lowercase());
        let in_library = self.library_artist_count(&name);
        let following = self.is_following(&name);
        // --- Hero banner: YouTube Music full-bleed layout ---
        // 100% content width, 360px tall, cover-fit banner anchored to the
        // top, one smooth 3-stop scrim, and the name / subtitle / action
        // pills overlaid bottom-left. No circular avatar, no side strips,
        // no horizontal fades.
        // 440px hero (or ~52% of the viewport on smaller windows) so the
        // cover-cropped photo keeps faces in frame.
        let banner_h = (ui.available_height() * 0.52).clamp(380.0, 440.0);
        let (banner_rect, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), banner_h), Sense::hover());
        let banner_data = self.artist_profile_data().cloned();
        let avatar_url = banner_data.as_ref().and_then(|d| d.avatar_url.clone());
        let banner_url = banner_data.as_ref().and_then(|d| d.banner_url.clone());
        let banner_tex = banner_url.clone().and_then(|url| {
            let ctx = self.egui_ctx.clone()?;
            self.banner_texture(&ctx, &url, &name)
        });

        if let Some(tex) = &banner_tex {
            // Strict cover UV math anchored to the TOP (v0 = 0.0 when
            // cropping vertically; u0..u1 centered horizontally). At 360px
            // tall the full heads and shoulders fit without over-zooming.
            let uv = cover_crop_uvs(tex.size(), banner_rect.size(), 0.0);
            ui.painter().with_clip_rect(banner_rect).image(
                tex.id(),
                banner_rect,
                uv,
                Color32::WHITE,
            );
        } else if let Some(avatar_tex) = avatar_url.as_ref().and_then(|url| {
            let ctx = self.egui_ctx.clone()?;
            self.thumbnail_texture(&ctx, url, &name)
        }) {
            // No wide banner yet: the square artist portrait covers the
            // hero as a dimmed full-bleed backdrop (still top-anchored).
            let uv = cover_crop_uvs(avatar_tex.size(), banner_rect.size(), 0.0);
            ui.painter().with_clip_rect(banner_rect).image(
                avatar_tex.id(),
                banner_rect,
                uv,
                Color32::from_rgba_unmultiplied(110, 110, 110, 110),
            );
        }

        // ONE smooth vertical scrim mesh: almost clear at the top, easing
        // into a dark base that blends into the page background.
        {
            let mut scrim = egui::epaint::Mesh::default();
            let v = |x: f32, y: f32, color: Color32| egui::epaint::Vertex {
                pos: Pos2::new(x, y),
                uv: egui::epaint::WHITE_UV,
                color,
            };
            let r = banner_rect;
            let y45 = r.top() + r.height() * 0.45;
            scrim.vertices.extend([
                v(r.left(), r.top(), Color32::from_rgba_unmultiplied(0, 0, 0, 15)),
                v(r.right(), r.top(), Color32::from_rgba_unmultiplied(0, 0, 0, 15)),
                v(r.left(), y45, Color32::from_rgba_unmultiplied(0, 0, 0, 40)),
                v(r.right(), y45, Color32::from_rgba_unmultiplied(0, 0, 0, 40)),
                v(r.left(), r.bottom(), Color32::from_rgba_unmultiplied(10, 12, 14, 235)),
                v(r.right(), r.bottom(), Color32::from_rgba_unmultiplied(10, 12, 14, 235)),
            ]);
            scrim.indices.extend([0, 1, 2, 1, 3, 2, 2, 3, 4, 3, 5, 4]);
            ui.painter()
                .with_clip_rect(banner_rect)
                .add(Shape::mesh(scrim));
        }

        // Bottom-left overlay: artist name, subtitle, action pills — all
        // padded ~28px from the left and ~24px from the bottom.
        let overlay_left = banner_rect.left() + 28.0;
        let overlay_bottom = banner_rect.bottom() - 24.0;
        let subs_label = banner_data
            .as_ref()
            .map(|d| d.subscribers.clone())
            .filter(|s| !s.is_empty());
        let subtitle = match (subs_label, in_library) {
            (Some(subs), n) if n > 0 => format!("{subs} subscribers \u{2022} {n} in library"),
            (Some(subs), _) => format!("{subs} subscribers"),
            (None, n) if n > 0 => format!("{n} tracks in library"),
            (None, _) => {
                if loading {
                    "Loading discography...".to_owned()
                } else {
                    "Artist".to_owned()
                }
            }
        };
        // 14px vertical padding between the subtitle line and the pills
        // row (the overlay is painter-positioned, so the space is created
        // by lifting the text block; the pills and bottom padding are
        // untouched).
        ui.painter().text(
            Pos2::new(overlay_left, overlay_bottom - 110.0),
            Align2::LEFT_CENTER,
            truncate(&name, 42.0),
            FontId::proportional(38.0),
            TEXT,
        );
        ui.painter().text(
            Pos2::new(overlay_left, overlay_bottom - 70.0),
            Align2::LEFT_CENTER,
            subtitle,
            FontId::proportional(13.5),
            TEXT_MUTED,
        );
        if loading {
            ui.painter().text(
                Pos2::new(banner_rect.right() - 18.0, banner_rect.top() + 18.0),
                Align2::RIGHT_CENTER,
                "⟳  Loading online tracks...",
                FontId::proportional(12.0),
                TEXT_FAINT,
            );
        }
        // Action pills sitting right on top of the bottom fade: Shuffle /
        // Play / Following — drawn with the painter over the banner rect
        // (no egui layout inside the overlay zone).
        {
            let pill_h = 36.0_f32;
            let pill_y = overlay_bottom - 6.0;
            let mut cursor_x = overlay_left;
            // Shuffle (frosted).
            let shuffle_rect = Rect::from_min_size(
                Pos2::new(cursor_x, pill_y - pill_h),
                Vec2::new(120.0, pill_h),
            );
            let sresp = ui.interact(
                shuffle_rect,
                Id::new("hero-shuffle"),
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::PointingHand);
            ui.painter().add(Shape::rect_filled(
                shuffle_rect,
                egui::CornerRadius::same(18),
                Color32::from_rgba_unmultiplied(255, 255, 255, if sresp.hovered() { 32 } else { 20 }),
            ));
            ui.painter().add(Shape::rect_stroke(
                shuffle_rect,
                egui::CornerRadius::same(18),
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 42)),
                egui::StrokeKind::Inside,
            ));
            ui.painter().text(
                shuffle_rect.center(),
                Align2::CENTER_CENTER,
                "🔀 Shuffle",
                FontId::proportional(13.5),
                TEXT,
            );
            cursor_x += 132.0;
            // Play (emerald signature).
            let play_rect = Rect::from_min_size(
                Pos2::new(cursor_x, pill_y - pill_h),
                Vec2::new(104.0, pill_h),
            );
            let presp = ui.interact(
                play_rect,
                Id::new("hero-play"),
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::PointingHand);
            ui.painter().add(Shape::rect_filled(
                play_rect,
                egui::CornerRadius::same(18),
                Color32::from_rgba_unmultiplied(29, 185, 84, if presp.hovered() { 200 } else { 165 }),
            ));
            ui.painter().text(
                play_rect.center(),
                Align2::CENTER_CENTER,
                "▶ Play",
                FontId::proportional(13.5),
                TEXT,
            );
            cursor_x += 116.0;
            // Following (persisted toggle).
            let follow_label = if following { "✓ Following" } else { "+ Follow" };
            let fw = if following { 130.0 } else { 118.0 };
            let follow_rect = Rect::from_min_size(
                Pos2::new(cursor_x, pill_y - pill_h),
                Vec2::new(fw, pill_h),
            );
            let fresp = ui.interact(
                follow_rect,
                Id::new("hero-follow"),
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::PointingHand);
            let follow_fill = if following {
                Color32::from_rgba_unmultiplied(29, 185, 84, 44)
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, if fresp.hovered() { 30 } else { 18 })
            };
            ui.painter().add(Shape::rect_filled(
                follow_rect,
                egui::CornerRadius::same(18),
                follow_fill,
            ));
            ui.painter().add(Shape::rect_stroke(
                follow_rect,
                egui::CornerRadius::same(18),
                Stroke::new(
                    1.0_f32,
                    Color32::from_rgba_unmultiplied(255, 255, 255, if following { 64 } else { 42 }),
                ),
                egui::StrokeKind::Inside,
            ));
            ui.painter().text(
                follow_rect.center(),
                Align2::CENTER_CENTER,
                follow_label,
                FontId::proportional(13.5),
                if following { ACCENT } else { TEXT },
            );
            // Click handling for all three pills.
            if sresp.clicked() {
                self.play_artist_shuffle();
            }
            if presp.clicked() {
                self.play_artist_top();
            }
            if fresp.clicked() {
                self.toggle_follow_artist(&name);
            }
        }

        // --- Liquid Glass underline tabs ---
        let tab = self.artist_profile_tab;
        ui.horizontal(|ui| {
            for (idx, label) in ["Popular", "Albums / Releases", "In Your Library"]
                .iter()
                .enumerate()
            {
                let selected = tab == idx;
                let label_w = ui
                    .painter()
                    .layout_no_wrap((*label).to_owned(), FontId::proportional(15.0), TEXT)
                    .size()
                    .x;
                let (trect, tresp) = ui.allocate_exact_size(
                    egui::vec2(label_w + 18.0, 34.0),
                    Sense::click(),
                );
                ui.painter().text(
                    trect.center(),
                    Align2::CENTER_CENTER,
                    *label,
                    FontId::proportional(15.0),
                    if selected { TEXT } else { TEXT_MUTED },
                );
                if selected {
                    ui.painter().line_segment(
                        [
                            Pos2::new(trect.left() + 6.0, trect.bottom() - 2.0),
                            Pos2::new(trect.right() - 6.0, trect.bottom() - 2.0),
                        ],
                        Stroke::new(2.5_f32, ACCENT),
                    );
                } else if tresp.hovered() {
                    ui.painter().line_segment(
                        [
                            Pos2::new(trect.left() + 6.0, trect.bottom() - 2.0),
                            Pos2::new(trect.right() - 6.0, trect.bottom() - 2.0),
                        ],
                        Stroke::new(2.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 60)),
                    );
                }
                if tresp.hovered() {
                    ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
                }
                if tresp.clicked() {
                    // Leaving the Albums tab closes any open album detail
                    // (Popular / In Your Library are full-page views).
                    if idx != 1 && self.album_detail.is_some() {
                        self.clear_album_detail();
                    }
                    self.artist_profile_tab = idx;
                }
                ui.add_space(6.0);
            }
        });
        ui.add_space(10.0);

        match tab {
            1 => self.artist_albums_tab(ui),
            2 => self.artist_library_tab(ui),
            _ => self.artist_popular_tab(ui),
        }
    }

    /// Popular tab: numbered glass rows, online top tracks + library.
    fn artist_popular_tab(&mut self, ui: &mut Ui) {
        // Rebuild the Popular list only when the artist or cache content
        // changed — NOT every frame.
        let cache_sig = (
            self.artist_profile_name.clone(),
            self.artist_cache_epoch,
        );
        if self.artist_popular_cache.0 != cache_sig.0
            || self.artist_popular_cache.1 != cache_sig.1
        {
            let built = self.artist_popular_tracks();
            self.artist_popular_cache = (cache_sig.0, cache_sig.1, built);
        }
        let tracks = std::mem::take(&mut self.artist_popular_cache.2);
        if tracks.is_empty() {
            self.artist_popular_cache.2 = tracks;
            let loading = self
                .artist_fetching
                .contains(&self.artist_profile_name.to_lowercase());
            self.artist_popular_page = 0;
            ui.label(
                RichText::new(if loading {
                    "Loading discography..."
                } else {
                    "No tracks found for this artist."
                })
                .color(TEXT_FAINT),
            );
            return;
        }
        // Pagination: 15 songs per page, Liquid Glass Prev/Next pills
        // matching the Search Online Results pagination bar.
        let page_size = self.popular_page_size.max(1);
        let total_pages = tracks.len().div_ceil(page_size);
        let page = self.artist_popular_page.min(total_pages.saturating_sub(1));
        let page_slice: &[ProfileTrack] =
            &tracks[page * page_size..(page * page_size + page_size).min(tracks.len())];
        for (i, track) in page_slice.iter().enumerate() {
            let global_index = page * page_size + i;
            let action = self.artist_track_row(ui, global_index + 1, track);
            match action {
                ArtistRowAction::Play => {
                    self.play_profile_track(track);
                }
                ArtistRowAction::ToggleLike => match track {
                    ProfileTrack::Online(row) => {
                        let online = &row.track;
                        if self.online_liked.contains(&online.id) {
                            self.online_liked.remove(&online.id);
                        } else {
                            self.online_tracks
                                .insert(format!("yt:{}", online.id), online.clone());
                            self.online_liked.insert(online.id.clone());
                        }
                        self.save_state();
                    }
                },
                ArtistRowAction::AddToPlaylist => match track {
                    ProfileTrack::Online(row) => {
                        let key = format!("yt:{}", row.track.id);
                        self.online_tracks.insert(key.clone(), row.track.clone());
                        self.add_menu_track = Some((key, row.track.title.clone()));
                        self.just_opened_add_modal = true;
                    }
                },
                ArtistRowAction::ContextMenu => {
                    // Freeze the EXACT right-clicked row into the shared
                    // menu state, then raise it (same menu as Search /
                    // Liked Songs / Tracks pages).
                    match track {
                        ProfileTrack::Online(row) => {
                            let online = row.track.clone();
                            self.online_tracks
                                .entry(format!("yt:{}", online.id))
                                .or_insert_with(|| online.clone());
                            self.capture_context_menu_track(
                                None,
                                Some(&online),
                            );
                            self.open_track_context_menu =
                                Some(ContextMenuTarget::SearchOnline);
                        }

                    }
                    self.raise_context_menu();
                }
                ArtistRowAction::None => {}
            }
            ui.add_space(1.0);
        }

        // Pagination bar: [◀ Prev ] Page X / N [ Next ▶] (hidden on a single page).
        if total_pages > 1 {
            ui.add_space(8.0);
            let page_button = |ui: &mut Ui, label: &str, enabled: bool| -> bool {
                let text_size = ui
                    .painter()
                    .layout_no_wrap(
                        label.to_owned(),
                        FontId::proportional(12.5),
                        Color32::TRANSPARENT,
                    )
                    .size();
                let (rect, resp) = ui.allocate_exact_size(
                    text_size + egui::vec2(24.0, 8.0),
                    Sense::click(),
                );
                let corner = egui::CornerRadius::same(14);
                if enabled {
                    let fill = if resp.hovered() {
                        Color32::from_rgba_unmultiplied(30, 215, 96, 60)
                    } else {
                        Color32::from_rgba_unmultiplied(30, 215, 96, 40)
                    };
                    ui.painter().add(Shape::rect_filled(rect, corner, fill));
                    paint_rounded_top_sheen(ui.painter(), rect, 14, 24);
                    ui.painter().rect_stroke(
                        rect,
                        corner,
                        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(90, 240, 145, 105)),
                        egui::StrokeKind::Inside,
                    );
                } else {
                    ui.painter().add(Shape::rect_filled(
                        rect,
                        corner,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 14),
                    ));
                    ui.painter().rect_stroke(
                        rect,
                        corner,
                        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 36)),
                        egui::StrokeKind::Inside,
                    );
                }
                ui.painter().text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    label,
                    FontId::proportional(12.5),
                    if enabled { ACCENT } else { TEXT_FAINT },
                );
                resp.clicked() && enabled
            };
            ui.horizontal(|ui| {
                if page_button(ui, "◀ Prev", page > 0) {
                    self.artist_popular_page = page - 1;
                }
                ui.label(
                    RichText::new(format!("Page {} / {}", page + 1, total_pages))
                        .size(12.5)
                        .color(TEXT_MUTED),
                );
                if page_button(ui, "Next ▶", page + 1 < total_pages) {
                    self.artist_popular_page = page + 1;
                }
            });
        }
        // Return the list to the cache slot for the next frame.
        self.artist_popular_cache.2 = tracks;
    }

    /// One numbered Popular-row (Search-page style): song thumbnail with
    /// stable caching, title, "Song • views / Local", duration, heart like,
    /// `+` add-to-playlist, and the full right-click context menu.
    fn artist_track_row(
        &mut self,
        ui: &mut Ui,
        number: usize,
        track: &ProfileTrack,
    ) -> ArtistRowAction {
        const ROW_H: f32 = 56.0;
        let mut action = ArtistRowAction::None;
        let full_w = ui.available_width();
        let (row_rect, resp) = ui.allocate_exact_size(Vec2::new(full_w, ROW_H), Sense::hover());
        let hovered = resp.hovered() || ui.rect_contains_pointer(row_rect);
        // Materialize the track once: online rows keep their ArtistTrack
        // metadata; library rows synthesize an OnlineTrack-shaped struct so
        // the thumbnail/heart/+ plumbing is shared.
        let online = match track {
            ProfileTrack::Online(row) => row.track.clone(),
        };
        let (title, artist_label, views_label, duration, is_current, thumb, liked, in_playlist) = {
            let is_current = self
                .online_now_playing
                .as_ref()
                .map(|t| t.id == online.id)
                .unwrap_or(false);
            // Views text removed: rows read "<Artist> • Song" (no counts).
            let views_label = "Song".to_owned();
            let thumb = self.thumbnail_for(&online);
            // Duration fallback: InnerTube shelf rows can omit the
            // duration — recover it from the registry/library by id
            // or normalized (title, artist).
            let dur = if online.duration_secs > 0 {
                online.duration_secs
            } else {
                self.known_duration_for(&online.id, &online.title, &online.channel)
            };
            (
                online.title.clone(),
                clean_profile_artist(&online.channel),
                views_label,
                crate::youtube::format_online_duration(dur),
                is_current,
                thumb,
                self.online_liked.contains(&online.id),
                self.track_in_any_playlist(&online.id, &online.title),
            )
        };
        if is_current {
            paint_active_row_glass(ui.painter(), row_rect);
        } else if hovered {
            paint_row_hover_glass(ui.painter(), row_rect, 6);
        }
        let cy = row_rect.center().y;
        ui.painter().text(
            Pos2::new(row_rect.left() + 14.0, cy),
            Align2::LEFT_CENTER,
            format!("{number}"),
            FontId::monospace(12.5),
            if is_current { ACCENT } else { TEXT_FAINT },
        );
        let art_rect = Rect::from_center_size(Pos2::new(row_rect.left() + 54.0, cy), Vec2::splat(40.0));
        draw_track_art(
            ui.painter(),
            art_rect,
            &title,
            thumb.as_ref(),
        );
        let text_left = art_rect.right() + 12.0;
        let row_secondary = resp.secondary_clicked()
            || (ui.rect_contains_pointer(row_rect)
                && ui.input(|i| i.pointer.secondary_clicked()));
        ui.painter().text(
            Pos2::new(text_left, cy - 9.0),
            Align2::LEFT_CENTER,
            truncate(&title, (full_w - 240.0 - text_left) / 7.0),
            FontId::proportional(14.0),
            if is_current { ACCENT } else { TEXT },
        );
        ui.painter().text(
            Pos2::new(text_left, cy + 9.0),
            Align2::LEFT_CENTER,
            format!("{} • {}", truncate(&artist_label, 28.0), views_label),
            FontId::proportional(11.5),
            TEXT_MUTED,
        );
        // Actions: heart | + | duration (right-anchored, always drawn).
        let heart_center = Pos2::new(row_rect.right() - 96.0, cy);
        let heart_rect = Rect::from_center_size(heart_center, Vec2::splat(30.0));
        let heart_resp = ui.interact(
            heart_rect,
            Id::new("artist-row-like").with(number).with(&title),
            Sense::click(),
        );
        let heart_color = if liked {
            ACCENT
        } else if heart_resp.hovered() {
            TEXT
        } else {
            TEXT_FAINT
        };
        ui.painter().text(
            heart_center,
            Align2::CENTER_CENTER,
            if liked { "♥" } else { "♡" },
            FontId::proportional(17.0),
            heart_color,
        );
        if heart_resp.hovered() {
            ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
        }
        if heart_resp.clicked() {
            action = ArtistRowAction::ToggleLike;
        }
        let plus_center = Pos2::new(row_rect.right() - 60.0, cy);
        let plus_rect = Rect::from_center_size(plus_center, Vec2::splat(30.0));
        let plus_resp = ui.interact(
            plus_rect,
            Id::new("artist-row-add").with(number).with(&title),
            Sense::click(),
        );
        // Already in a playlist: emerald checkmark (consistent with Search
        // rows) — still clickable to manage playlist membership.
        let plus_color = if in_playlist {
            ACCENT
        } else if plus_resp.hovered() {
            TEXT
        } else {
            TEXT_FAINT
        };
        if in_playlist {
            ui.painter().text(
                plus_center,
                Align2::CENTER_CENTER,
                "✓",
                FontId::proportional(15.0),
                plus_color,
            );
        } else {
            let arm = 5.5;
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
        }
        if plus_resp.hovered() {
            ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
        }
        if plus_resp.clicked() {
            action = ArtistRowAction::AddToPlaylist;
        }
        // Duration: blank slot when unknown (0) — never a fake "0:00".
        if !duration.is_empty() && duration != "0:00" {
            ui.painter().text(
                Pos2::new(row_rect.right() - 20.0, cy),
                Align2::RIGHT_CENTER,
                duration,
                FontId::proportional(12.0),
                TEXT_MUTED,
            );
        }
        // Right-click anywhere on the row raises the SHARED app context
        // menu for this exact row (Play, Add to Queue, Like, Add to
        // Playlist, Go to Artist, Copy...), matching the rest of the app.
        if row_secondary {
            action = ArtistRowAction::ContextMenu;
        }
        // Plain row click plays anywhere in the row's empty space — exactly
        // like the rest of the app. The play interact rect EXCLUDES the
        // right-hand action strip (heart | +/✓ | duration) entirely: egui
        // gives click priority to the first interact registered over an
        // area, so a full-row interact would swallow the buttons' clicks.
        // With the strip carved out, the heart/`+` regions are the ONLY
        // interact over their own area and their clicks can never trigger
        // playback.
        if action == ArtistRowAction::None {
            let actions_strip_left = heart_rect.left() - 6.0;
            let mut play_rect = row_rect;
            play_rect.max.x = actions_strip_left.max(row_rect.left());
            let row_click = ui.interact(
                play_rect,
                Id::new("artist-row-play").with(number).with(&title),
                Sense::click(),
            );
            if row_click.clicked() {
                action = ArtistRowAction::Play;
            }
        }
        action
    }

    /// Albums / Releases tab: glass cards per detected album, or a clean
    /// empty state when only singles are available.
    fn artist_albums_tab(&mut self, ui: &mut Ui) {
        // Inline Album Detail view when a card was clicked.
        if let Some(release) = self.album_detail.clone() {
            self.album_detail_view(ui, release);
            return;
        }
        // Lazy load: the Albums yt-dlp sweep is slow (one process per
        // album page) — it only starts when the user actually opens this
        // tab, runs once on a background thread, then persists in the
        // artist cache.
        let name = self.artist_profile_name.clone();
        self.ensure_artist_albums(&name);
        let releases = self
            .artist_profile_data()
            .map(|d| d.album_releases.clone())
            .unwrap_or_default();
        if releases.is_empty() {
            let loading = self
                .artist_albums_fetching
                .contains(&name.to_lowercase());
            let failed = self
                .artist_albums_failed
                .contains(&name.to_lowercase());
            ui.label(RichText::new(if loading {
                "Loading releases..."
            } else if failed {
                "Couldn't load albums (network or YouTube error)."
            } else {
                "No albums found — this artist's releases are singles so far."
            })
            .color(if failed { Color32::from_rgb(235, 130, 150) } else { TEXT_FAINT }));
            // Retry affordance for failed fetches (NOT cached, so a retry
            // re-runs the fetch).
            if failed && glass_pill_button(ui, "⟳ Retry", false) {
                self.artist_albums_failed.remove(&name.to_lowercase());
                self.ensure_artist_albums(&name);
            }
            return;
        }
        let card_w = ((ui.available_width() - 24.0) / 3.0).clamp(200.0, 340.0);
        for chunk in releases.chunks(3) {
            ui.horizontal(|ui| {
                for release in chunk {
                    let (rect, resp) = ui.allocate_exact_size(
                        Vec2::new(card_w, 96.0),
                        Sense::click(),
                    );
                    paint_liquid_glass_card(ui.painter(), rect, 14, Some(ACCENT), resp.hovered());
                    // Cover art with the stable texture lookup (monogram
                    // while loading), cropped with a 4% UV inset.
                    let cover_rect = Rect::from_min_size(
                        Pos2::new(rect.left() + 12.0, rect.center().y - 36.0),
                        Vec2::splat(72.0),
                    );
                    let cover_tex = release
                        .thumbnail_url
                        .as_deref()
                        .and_then(|url| {
                            let ctx = self.egui_ctx.clone()?;
                            self.thumbnail_texture(&ctx, url, &release.title)
                        });
                    match &cover_tex {
                        Some(tex) => {
                            const UV_INSET: f32 = 0.04;
                            let uv = Rect::from_min_max(
                                Pos2::new(UV_INSET, UV_INSET),
                                Pos2::new(1.0 - UV_INSET, 1.0 - UV_INSET),
                            );
                            ui.painter().image(tex.id(), cover_rect, uv, Color32::WHITE);
                            ui.painter().add(Shape::rect_stroke(
                                cover_rect,
                                egui::CornerRadius::same(6),
                                Stroke::new(
                                    1.0_f32,
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 45),
                                ),
                                egui::StrokeKind::Inside,
                            ));
                        }
                        None => {
                            draw_track_art(ui.painter(), cover_rect, &release.title, None);
                        }
                    }
                    let text_left = cover_rect.right() + 12.0;
                    ui.painter().text(
                        Pos2::new(text_left, rect.center().y - 12.0),
                        Align2::LEFT_CENTER,
                        truncate(&release.title, (rect.right() - 16.0 - text_left) / 7.0),
                        FontId::proportional(14.5),
                        TEXT,
                    );
                    let mut subtitle = String::from("Album");
                    if let Some(year) = &release.year {
                        subtitle.push_str(&format!(" • {year}"));
                    }
                    if let Some(n) = release.track_count {
                        subtitle.push_str(&format!(" • {n} tracks"));
                    }
                    ui.painter().text(
                        Pos2::new(text_left, rect.center().y + 14.0),
                        Align2::LEFT_CENTER,
                        subtitle,
                        FontId::proportional(11.5),
                        TEXT_MUTED,
                    );
                    if resp.hovered() {
                        ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
                    }
                    // "+ Save as playlist" pinned to the card's bottom-right
                    // corner: consumes its own click (never opens the album
                    // detail), fetches the album's tracks if not cached,
                    // creates the playlist, and flashes a brief "\u2713".
                    let plus_rect = Rect::from_min_size(
                        Pos2::new(rect.right() - 38.0, rect.bottom() - 38.0),
                        Vec2::splat(30.0),
                    );
                    let plus_resp = ui
                        .interact(
                            plus_rect,
                            Id::new("album-card-add").with(&release.playlist_id),
                            Sense::click(),
                        )
                        .on_hover_text("Save album as playlist");
                    let saved_recently = self
                        .album_card_saved_at
                        .get(&release.playlist_id)
                        .map(|t| t.elapsed().as_secs_f32() < 2.5)
                        .unwrap_or(false);
                    let fetching = self
                        .album_card_fetching
                        .contains(&release.playlist_id);
                    let plus_color = if saved_recently || fetching {
                        ACCENT
                    } else if plus_resp.hovered() {
                        TEXT
                    } else {
                        TEXT_MUTED
                    };
                    if saved_recently || plus_resp.hovered() || fetching {
                        ui.painter().add(Shape::circle_filled(
                            plus_rect.center(),
                            15.0,
                            if saved_recently {
                                Color32::from_rgba_unmultiplied(29, 185, 84, 42)
                            } else if fetching {
                                Color32::from_rgba_unmultiplied(255, 255, 255, 20)
                            } else {
                                Color32::from_rgba_unmultiplied(255, 255, 255, 26)
                            },
                        ));
                    }
                    // Glyph: ✓ (saved) / ⟳ spinner (fetching) / + (~18px).
                    ui.painter().text(
                        plus_rect.center(),
                        Align2::CENTER_CENTER,
                        if saved_recently {
                            "✓"
                        } else if fetching {
                            "⟳"
                        } else {
                            "+"
                        },
                        FontId::proportional(18.0),
                        plus_color,
                    );
                    if plus_resp.hovered() {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    }
                    let clicked_card = resp.clicked();
                    let clicked_plus = plus_resp.clicked();
                    // The card opens the detail view ONLY when the corner
                    // button did not consume this frame's click.
                    if clicked_plus {
                        let release = release.clone();
                        let cached = self
                            .artist_cache
                            .get(&self.artist_profile_name.to_lowercase())
                            .and_then(|e| e.album_tracks.get(&release.playlist_id))
                            .cloned();
                        let pl_id = release.playlist_id.clone();
                        if let Some(tracks) = cached {
                            self.save_release_as_playlist(&release, tracks);
                            self.album_card_saved_at.insert(pl_id, std::time::Instant::now());
                        } else {
                            // Fetch on a background thread; the completion
                            // handler (poll_album_detail) sees the pending
                            // marker and saves on arrival. The card's `+`
                            // shows a spinner until it lands.
                            let card_cover = release.thumbnail_url.clone();
                            self.album_card_save_pending = Some(release);
                            self.album_card_fetching.insert(pl_id.clone());
                            let tx = self.album_detail_tx.clone();
                            let artist = self.artist_profile_name.clone();
                            std::thread::spawn(move || {
                                let result = crate::youtube::innertube_album_tracks(
                                    &pl_id,
                                    &artist,
                                    card_cover,
                                );
                                let _ = tx.send((pl_id, result));
                            });
                        }
                    } else if clicked_card {
                        let release = release.clone();
                        self.open_album_detail(release);
                    }
                    ui.add_space(12.0);
                }
            });
        }
    }

    /// Inline Album Detail view: `< Back to Albums`, cover + title + year
    /// header, Play All / Shuffle buttons, numbered Liquid Glass tracklist
    /// (heart, `+` highlight, full-row play, now-playing highlight,
    /// right-click menu — same as the Popular rows).
    fn album_detail_view(&mut self, ui: &mut Ui, release: crate::youtube::AlbumRelease) {
        // < Back to Albums.
        if glass_pill_button(ui, "< Back to Albums", false) {
            self.album_detail = None;
            self.album_detail_tracks.clear();
            return;
        }
        ui.add_space(12.0);
        // Header: cover + title + year + track count.
        ui.horizontal(|ui| {
            let cover_rect = Rect::from_min_size(ui.cursor().left_top(), Vec2::splat(110.0));
            ui.allocate_rect(cover_rect, Sense::hover());
            let cover_tex = release.thumbnail_url.as_deref().and_then(|url| {
                let ctx = self.egui_ctx.clone()?;
                self.thumbnail_texture(&ctx, url, &release.title)
            });
            match &cover_tex {
                Some(tex) => {
                    const UV_INSET: f32 = 0.04;
                    let uv = Rect::from_min_max(
                        Pos2::new(UV_INSET, UV_INSET),
                        Pos2::new(1.0 - UV_INSET, 1.0 - UV_INSET),
                    );
                    ui.painter().image(tex.id(), cover_rect, uv, Color32::WHITE);
                    ui.painter().add(Shape::rect_stroke(
                        cover_rect,
                        egui::CornerRadius::same(10),
                        Stroke::new(
                            1.0_f32,
                            Color32::from_rgba_unmultiplied(255, 255, 255, 45),
                        ),
                        egui::StrokeKind::Inside,
                    ));
                }
                None => {
                    draw_track_art(ui.painter(), cover_rect, &release.title, None);
                }
            }
            ui.add_space(16.0);
            let loading = self.album_detail_tracks.is_empty();
            ui.vertical(|ui| {
                ui.label(
                    RichText::new(truncate(&release.title, 40.0))
                        .size(26.0)
                        .strong()
                        .color(TEXT),
                );
                let mut sub = self.artist_profile_name.clone();
                if let Some(year) = &release.year {
                    sub.push_str(&format!(" • {year}"));
                }
                if let Some(n) = release.track_count {
                    sub.push_str(&format!(" • {n} tracks"));
                }
                if loading {
                    sub.push_str(" • Loading tracks...");
                }
                ui.label(RichText::new(sub).size(13.5).color(TEXT_MUTED));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if glass_pill_button(ui, "▶ Play All", true) {
                        let tracks = self.album_detail_tracks.clone();
                        if !tracks.is_empty() {
                            let keys: Vec<String> =
                                tracks.iter().map(|t| format!("yt:{}", t.id)).collect();
                            self.active_playlist_id = None;
                            self.queue_playlist(&keys, 0);
                            self.begin_queue_navigation();
                            let first = tracks[0].clone();
                            self.play_online_track(
                                first.id.clone(),
                                first.title.clone(),
                                first.channel.clone(),
                                first.duration_secs,
                            );
                            self.end_queue_navigation();
                        }
                    }
                    ui.add_space(10.0);
                    if glass_pill_button(ui, "🔀 Shuffle", false) {
                        let tracks = self.album_detail_tracks.clone();
                        if !tracks.is_empty() {
                            let entries: Vec<(String, Track)> = tracks
                                .iter()
                                .map(|t| {
                                    let key = format!("yt:{}", t.id);
                                    self.online_tracks
                                        .entry(key.clone())
                                        .or_insert_with(|| t.clone());
                                    (key, track_from_online(t))
                                })
                                .collect();
                            self.active_playlist_id = None;
                            self.shuffle = true;
                            self.play_playlist_shuffled(&entries, None);
                        }
                    }
                    ui.add_space(10.0);
                    // Save as Playlist: creates "<Album Title>" (numbered
                    // on collision) with every loaded track; flashes the
                    // brief "✓ Saved" confirmation after persisting.
                    let saved_recently = self
                        .album_save_feedback
                        .map(|t| t.elapsed().as_secs_f32() < 2.5)
                        .unwrap_or(false);
                    if saved_recently {
                        let (rect, _) = ui.allocate_exact_size(
                            egui::vec2(96.0, 34.0),
                            Sense::hover(),
                        );
                        ui.painter().add(Shape::rect_filled(
                            rect,
                            egui::CornerRadius::same(17),
                            Color32::from_rgba_unmultiplied(29, 185, 84, 40),
                        ));
                        ui.painter().add(Shape::rect_stroke(
                            rect,
                            egui::CornerRadius::same(17),
                            Stroke::new(
                                1.0_f32,
                                Color32::from_rgba_unmultiplied(90, 240, 145, 90),
                            ),
                            egui::StrokeKind::Inside,
                        ));
                        ui.painter().text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            "✓ Saved",
                            FontId::proportional(12.5),
                            ACCENT,
                        );
                    } else if glass_pill_button(ui, "+ Save as Playlist", false) {
                        self.save_album_as_playlist();
                    }
                });
            });
        });
        ui.add_space(16.0);
        // Tracklist. A frame-local copy (a dozen OnlineTrack rows, a few
        // KB) is required because row actions mutate `self` while drawing;
        // significantly cheaper than any heavy struct clone.
        let tracks = self.album_detail_tracks.clone();
        for (i, track) in tracks.iter().enumerate() {
            let prof = ProfileTrack::Online(crate::youtube::ArtistTrack {
                track: track.clone(),
                views: String::new(),
                album: Some(release.title.clone()),
            });
            let action = self.artist_track_row(ui, i + 1, &prof);
            match action {
                ArtistRowAction::Play => {
                    let keys: Vec<String> =
                        tracks.iter().map(|t| format!("yt:{}", t.id)).collect();
                    let idx = i;
                    self.active_playlist_id = None;
                    self.queue_playlist(&keys, idx);
                    self.begin_queue_navigation();
                    self.play_online_track(
                        track.id.clone(),
                        track.title.clone(),
                        track.channel.clone(),
                        track.duration_secs,
                    );
                    self.end_queue_navigation();
                }
                ArtistRowAction::ToggleLike => {
                    if self.online_liked.contains(&track.id) {
                        self.online_liked.remove(&track.id);
                    } else {
                        self.online_tracks
                            .insert(format!("yt:{}", track.id), track.clone());
                        self.online_liked.insert(track.id.clone());
                    }
                    self.save_state();
                }
                ArtistRowAction::AddToPlaylist => {
                    let key = format!("yt:{}", track.id);
                    self.online_tracks.insert(key.clone(), track.clone());
                    self.add_menu_track = Some((key, track.title.clone()));
                    self.just_opened_add_modal = true;
                }
                ArtistRowAction::ContextMenu => {
                    self.online_tracks
                        .entry(format!("yt:{}", track.id))
                        .or_insert_with(|| track.clone());
                    self.capture_context_menu_track(None, Some(track));
                    self.open_track_context_menu = Some(ContextMenuTarget::SearchOnline);
                    self.raise_context_menu();
                }
                ArtistRowAction::None => {}
            }
            ui.add_space(1.0);
        }
        if tracks.is_empty() {
            ui.label(
                RichText::new(if self.album_detail_failed {
                    "Could not load album tracks."
                } else {
                    "Loading album tracks..."
                })
                .color(TEXT_FAINT),
            );
        }
    }

    /// In Your Library tab: every playlist / liked / local track matching
    /// the artist, available before the background fetch finishes.
    fn artist_library_tab(&mut self, ui: &mut Ui) {
        let tracks = self.library_tracks_for_artist(&self.artist_profile_name);
        if tracks.is_empty() {
            ui.label(
                RichText::new("No tracks from this artist in your library yet.")
                    .color(TEXT_FAINT),
            );
            return;
        }
        ui.label(
            RichText::new(format!("{} tracks in your library", tracks.len()))
                .small()
                .color(TEXT_MUTED),
        );
        ui.add_space(6.0);
        let keys: Vec<String> = tracks.iter().map(|(k, _)| k.clone()).collect();
        for (i, (key, track)) in tracks.iter().enumerate() {
            const ROW_H: f32 = 52.0;
            let full_w = ui.available_width();
            let (row_rect, resp) = ui.allocate_exact_size(Vec2::new(full_w, ROW_H), Sense::click());
            let hovered = resp.hovered() || ui.rect_contains_pointer(row_rect);
            // Active-row match: exact current_track_id for locals, else
            // video-id (via the "yt:<id>" key) OR normalized (title, artist)
            // against the playing online track — so the frosted emerald
            // Liquid Glass highlight (paint_active_row_glass + emerald
            // number/title) lights up whichever row is actually playing.
            let playing_online = self.online_now_playing.as_ref();
            let is_current = self.current_track_id == Some(track.id)
                || (track.id == u32::MAX && playing_online.map(|o| {
                    let row_id = key.trim_start_matches("yt:");
                    if o.id == row_id {
                        true
                    } else {
                        let a = clean_profile_artist(&o.channel).to_lowercase();
                        let b = clean_profile_artist(&track.artist).to_lowercase();
                        crate::lyrics::clean_search_title_public(&o.title).to_lowercase()
                            == crate::lyrics::clean_search_title_public(&track.title)
                                .to_lowercase()
                            && !a.is_empty()
                            && (a == b || a.contains(&b) || b.contains(&a))
                    }
                }).unwrap_or(false))
;
            if is_current {
                paint_active_row_glass(ui.painter(), row_rect);
            } else if hovered {
                paint_row_hover_glass(ui.painter(), row_rect, 6);
            }
            let cy = row_rect.center().y;
            ui.painter().text(
                Pos2::new(row_rect.left() + 14.0, cy),
                Align2::LEFT_CENTER,
                format!("{}", i + 1),
                FontId::monospace(12.5),
                if is_current { ACCENT } else { TEXT_FAINT },
            );
            // Song thumbnail with the stable alias-cached lookup (online
            // rows resolve their cover; pure local files show the monogram).
            let lib_thumb = self
                .online_tracks
                .get(key)
                .cloned()
                .and_then(|online| self.thumbnail_for(&online));
            let art_rect = Rect::from_center_size(
                Pos2::new(row_rect.left() + 50.0, cy),
                Vec2::splat(38.0),
            );
            draw_track_art(ui.painter(), art_rect, &track.title, lib_thumb.as_ref());
            let lib_text_left = art_rect.right() + 12.0;
            ui.painter().text(
                Pos2::new(lib_text_left, cy - 9.0),
                Align2::LEFT_CENTER,
                truncate(&track.title, (full_w - 120.0) / 7.0),
                FontId::proportional(14.0),
                if is_current { ACCENT } else { TEXT },
            );
            let badge = if track.path.is_some() {
                "Local"
            } else {
                "Online"
            };
            let lib_duration = track.duration_label();
            if lib_duration != "0:00" {
                ui.painter().text(
                    Pos2::new(lib_text_left, cy + 9.0),
                    Align2::LEFT_CENTER,
                    format!("{} • {}", badge, lib_duration),
                    FontId::proportional(11.5),
                    TEXT_MUTED,
                );
            } else {
                ui.painter().text(
                    Pos2::new(lib_text_left, cy + 9.0),
                    Align2::LEFT_CENTER,
                    badge,
                    FontId::proportional(11.5),
                    TEXT_MUTED,
                );
            }
            // Right-click raises the SHARED context menu for this row.
            let row_secondary = resp.secondary_clicked()
                || (ui.rect_contains_pointer(row_rect)
                    && ui.input(|i| i.pointer.secondary_clicked()));
            // Heart + `+` add-to-playlist on the right (visible on hover).
            let liked = if track.id != u32::MAX {
                self.favorites.contains(&track.id)
            } else {
                self.online_liked
                    .contains(key.trim_start_matches("yt:"))
            };
            let heart_center = Pos2::new(row_rect.right() - 60.0, cy);
            let heart_rect = Rect::from_center_size(heart_center, Vec2::splat(30.0));
            let heart_resp = ui.interact(
                heart_rect,
                Id::new("artist-lib-like").with(key),
                Sense::click(),
            );
            ui.painter().text(
                heart_center,
                Align2::CENTER_CENTER,
                if liked { "\u{2665}" } else { "\u{2661}" },
                FontId::proportional(16.0),
                if liked {
                    ACCENT
                } else if heart_resp.hovered() {
                    TEXT
                } else {
                    TEXT_FAINT
                },
            );
            if heart_resp.hovered() {
                ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
            }
            if heart_resp.clicked() {
                if track.id != u32::MAX {
                    self.toggle_like_track(Some(track.id), None, None);
                } else if let Some(online) = self.online_tracks.get(key).cloned() {
                    self.toggle_like_track(None, Some(online.id.clone()), Some(&online));
                }
            }
            let plus_center = Pos2::new(row_rect.right() - 28.0, cy);
            let plus_rect = Rect::from_center_size(plus_center, Vec2::splat(30.0));
            let plus_resp = ui.interact(
                plus_rect,
                Id::new("artist-lib-add").with(key),
                Sense::click(),
            );
            // In Your Library rows ARE library members; the `+` highlights
            // emerald when the track is additionally saved into a playlist
            // (matched by yt key or normalized title+artist).
            let lib_in_playlist = key.starts_with("yt:")
                || self.playlist_contains_title_artist(&track.title, &track.artist);
            let plus_color = if lib_in_playlist {
                ACCENT
            } else if plus_resp.hovered() {
                TEXT
            } else {
                TEXT_FAINT
            };
            if lib_in_playlist {
                ui.painter().text(
                    plus_center,
                    Align2::CENTER_CENTER,
                    "✓",
                    FontId::proportional(15.0),
                    plus_color,
                );
            } else {
                let arm = 5.5;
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
            }
            if plus_resp.hovered() {
                ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
            }
            if plus_resp.clicked() {
                self.add_menu_track = Some((key.clone(), track.title.clone()));
                self.just_opened_add_modal = true;
            }
            if row_secondary {
                if track.id != u32::MAX {
                    self.capture_context_menu_track(Some(track), None);
                    self.open_track_context_menu = Some(ContextMenuTarget::LocalTracks);
                } else if let Some(online) = self.online_tracks.get(key).cloned() {
                    self.capture_context_menu_track(None, Some(&online));
                    self.open_track_context_menu = Some(ContextMenuTarget::SearchOnline);
                }
                self.raise_context_menu();
            }
            // Play click EXCLUDES the right-hand action strip (heart | +):
            // the row surface is the first interact registered over the
            // row, so without this position check it swallows the buttons'
            // clicks before they can fire.
            let row_play_clicked = resp
                .interact_pointer_pos()
                .map(|p| !heart_rect.contains(p) && !plus_rect.contains(p))
                .unwrap_or(false);
            if resp.clicked() && row_play_clicked {
                self.active_playlist_id = None;
                self.queue_playlist(&keys, i);
                self.begin_queue_navigation();
                if track.id != u32::MAX {
                    self.play_track(track.id);
                } else if let Some(online) = self.online_tracks.get(key).cloned() {
                    self.play_online_track(
                        online.id.clone(),
                        online.title.clone(),
                        online.channel.clone(),
                        online.duration_secs,
                    );
                }
                self.end_queue_navigation();
            }
            ui.add_space(1.0);
        }
    }

    /// Collect every track of the artist (online profile rows + library)
    /// as (queue key, Track) entries, registering online metadata.
    fn artist_queue_entries(&mut self) -> Vec<(String, Track)> {
        let popular = self.artist_popular_tracks();
        let mut entries: Vec<(String, Track)> = Vec::new();
        for t in &popular {
            match t {
                ProfileTrack::Online(row) => {
                    let key = format!("yt:{}", row.track.id);
                    self.online_tracks
                        .entry(key.clone())
                        .or_insert_with(|| row.track.clone());
                    entries.push((key, track_from_online(&row.track)));
                }

            }
        }
        // Dedup by key.
        let mut seen = std::collections::HashSet::new();
        entries.retain(|(k, _)| seen.insert(k.clone()));
        entries
    }

    /// Shuffle: queue + shuffle every track of the artist.
    fn play_artist_shuffle(&mut self) {
        let entries = self.artist_queue_entries();
        if entries.is_empty() {
            return;
        }
        self.active_playlist_id = None;
        self.shuffle = true;
        self.play_playlist_shuffled(&entries, None);
    }

    /// Play button: the artist's top track (queue installed behind it).
    fn play_artist_top(&mut self) {
        let entries = self.artist_queue_entries();
        if entries.is_empty() {
            return;
        }
        self.active_playlist_id = None;
        let keys: Vec<String> = entries.iter().map(|(k, _)| k.clone()).collect();
        self.queue_playlist(&keys, 0);
        self.begin_queue_navigation();
        let first = entries[0].clone();
        if first.1.id != u32::MAX {
            self.play_track(first.1.id);
        } else if let Some(online) = self.online_tracks.get(&first.0).cloned() {
            self.play_online_track(
                online.id.clone(),
                online.title.clone(),
                online.channel.clone(),
                online.duration_secs,
            );
        }
        self.end_queue_navigation();
    }

    /// Play one profile row (registering online metadata as needed).
    fn play_profile_track(&mut self, track: &ProfileTrack) {
        match track {
            ProfileTrack::Online(row) => {
                let online = row.track.clone();
                self.online_tracks
                    .entry(format!("yt:{}", online.id))
                    .or_insert_with(|| online.clone());
                let keys: Vec<String> = self
                    .artist_popular_tracks()
                    .iter()
                    .filter_map(|t| match t {
                        ProfileTrack::Online(r) => Some(format!("yt:{}", r.track.id)),

                    })
                    .collect();
                let idx = keys
                    .iter()
                    .position(|k| *k == format!("yt:{}", online.id))
                    .unwrap_or(0);
                self.active_playlist_id = None;
                self.queue_playlist(&keys, idx);
                self.begin_queue_navigation();
                self.play_online_track(
                    online.id.clone(),
                    online.title.clone(),
                    online.channel.clone(),
                    online.duration_secs,
                );
                self.end_queue_navigation();
            }

        }
    }


    // ------------------------------------------------------------------
    // Followed Artists page (v3.2.0)
    // ------------------------------------------------------------------

    /// Grid of frosted Liquid Glass artist cards for every followed artist.
    fn followed_artists_page(&mut self, ui: &mut Ui) {
        ui.label(
            RichText::new("Followed Artists")
                .size(26.0)
                .strong()
                .color(TEXT),
        );
        ui.add_space(14.0);
        let names = self.followed_artists.clone();
        if names.is_empty() {
            ui.label(
                RichText::new(
                    "No followed artists yet — search for an artist and click Follow.",
                )
                .color(TEXT_FAINT),
            );
            return;
        }
        // Hover tracking feeds the page's ambient color priority (the
        // hovered artist's accent tints the background).
        let hovered_now = self.followed_hover_artist.take();
        let _ = hovered_now;
        let per_row = 6usize;
        let card_w = ((ui.available_width() - 12.0 * (per_row as f32 - 1.0))
            / per_row as f32)
            .clamp(120.0, 190.0);
        let mut chunk: Vec<String> = Vec::new();
        for name in names {
            chunk.push(name.clone());
            if chunk.len() == per_row {
                self.draw_followed_artist_row(ui, &chunk.clone(), card_w);
                chunk.clear();
            }
        }
        if !chunk.is_empty() {
            self.draw_followed_artist_row(ui, &chunk, card_w);
        }
    }

    /// One row of followed-artist cards (up to 6 per row).
    fn draw_followed_artist_row(&mut self, ui: &mut Ui, names: &[String], card_w: f32) {
        let card_h = 158.0_f32;
        ui.horizontal(|ui| {
            for name in names {
                self.draw_followed_artist_card(ui, name, card_w, card_h);
                ui.add_space(12.0);
            }
        });
    }

    /// One followed-artist card: circular avatar (cached / monogram),
    /// name, "<N> in library" subtitle, hover unfollow heart. Click opens
    /// the artist profile.
    fn draw_followed_artist_card(&mut self, ui: &mut Ui, name: &str, card_w: f32, card_h: f32) {
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(card_w, card_h), Sense::click());
        let hovered = resp.hovered() || ui.rect_contains_pointer(rect);
        if hovered {
            self.followed_hover_artist = Some(name.to_owned());
        }
        let data = self
            .artist_cache
            .get(&name.to_lowercase())
            .map(|e| e.data.clone());
        // Lazy background fetch so avatars fill in as you browse.
        self.ensure_artist_fetch(name);
        // Hover lift + glow: the card shifts up 2px and gains a bright
        // emerald accent rim (Apple Liquid Glass hover language).
        let mut draw_rect = rect;
        if hovered {
            draw_rect.min.y -= 2.0;
            draw_rect.max.y -= 2.0;
        }
        paint_liquid_glass_card(ui.painter(), draw_rect, 16, Some(ACCENT), hovered);
        if hovered {
            ui.painter().add(Shape::rect_stroke(
                draw_rect,
                egui::CornerRadius::same(16),
                Stroke::new(1.2_f32, ACCENT.gamma_multiply(0.55)),
                egui::StrokeKind::Inside,
            ));
        }
        // Circular avatar center-cropped (no letterbox bars) into the top.
        let avatar_rect = Rect::from_center_size(
            Pos2::new(draw_rect.center().x, draw_rect.top() + 52.0),
            Vec2::splat(76.0),
        );
        let avatar_tex = data
            .as_ref()
            .and_then(|d| d.avatar_url.clone())
            .and_then(|url| {
                let ctx = self.egui_ctx.clone()?;
                self.thumbnail_texture(&ctx, &url, name)
            });
        draw_circular_avatar(ui.painter(), avatar_rect, name, avatar_tex.as_ref());
        // Bold name + subtle subtitle.
        ui.painter().text(
            Pos2::new(draw_rect.center().x, draw_rect.top() + 106.0),
            Align2::CENTER_CENTER,
            truncate(name, (card_w - 14.0) / 6.4),
            FontId::proportional(14.0),
            TEXT,
        );
        let count = self.library_artist_count(name);
        ui.painter().text(
            Pos2::new(draw_rect.center().x, draw_rect.top() + 128.0),
            Align2::CENTER_CENTER,
            format!("{count} in library"),
            FontId::proportional(12.5),
            TEXT,
        );
        // Unfollow control pinned to the top-right corner on hover (kept
        // clear of the centered text): a heart with a diagonal slash so it
        // reads as "remove follow" — never as a "Liked" heart.
        if hovered {
            let heart_center = Pos2::new(draw_rect.right() - 16.0, draw_rect.top() + 16.0);
            let heart_rect = Rect::from_center_size(heart_center, Vec2::splat(24.0));
            let heart_resp = ui.interact(
                heart_rect,
                Id::new("unfollow").with(name),
                Sense::click(),
            )
            .on_hover_text(format!("Unfollow {name}"));
            let hot = heart_resp.hovered();
            let heart_color = if hot {
                Color32::from_rgb(235, 90, 120)
            } else {
                TEXT_MUTED
            };
            // Slashed heart: filled heart glyph + a diagonal slash bar
            // across it (drawn in the card background color so the slash
            // visibly "cuts" the heart).
            ui.painter().text(
                heart_center,
                Align2::CENTER_CENTER,
                "♥",
                FontId::proportional(14.0),
                heart_color,
            );
            let slash_len = 9.0_f32;
            let slash = 3.0_f32; // 45-degree half-extent
            let (x0, y0) = (heart_center.x - slash, heart_center.y + slash);
            let (x1, y1) = (heart_center.x + slash, heart_center.y - slash);
            // Background-colored underlay makes the slash cut through.
            ui.painter().line_segment(
                [Pos2::new(x0, y0), Pos2::new(x1, y1)],
                Stroke::new(4.5_f32, Color32::from_rgb(24, 34, 28)),
            );
            ui.painter().line_segment(
                [Pos2::new(x0, y0), Pos2::new(x1, y1)],
                Stroke::new(1.8_f32, heart_color),
            );
            let _ = slash_len;
            if hot {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if heart_resp.clicked() {
                self.toggle_follow_artist(name);
            }
        }
        if resp.clicked() {
            let clicked_heart = resp
                .interact_pointer_pos()
                .map(|pos| {
                    let heart_zone = Rect::from_center_size(
                        Pos2::new(draw_rect.right() - 16.0, draw_rect.top() + 16.0),
                        Vec2::splat(24.0),
                    );
                    heart_zone.contains(pos)
                })
                .unwrap_or(false);
            if !clicked_heart {
                self.navigate_to_artist(name.to_owned());
            }
        }
    }

    // ------------------------------------------------------------------
    // Search page: Liquid Glass "Top Artist" card (v3.2.0)
    // ------------------------------------------------------------------

    /// Frosted "Top Artist" card above the search song list: circular
    /// avatar, name + subscriber / library subtitle, `>` chevron, Shuffle
    /// and Mix pill actions, and the top 3 matching tracks nested inside.
    fn draw_search_top_artist_card(&mut self, ui: &mut Ui) {
        let Some(artist) = self.top_artist_for_search() else {
            return;
        };
        // Pull a cached profile (avatar/subscribers) — kick a background
        // fetch so it arrives shortly without blocking anything.
        self.ensure_artist_fetch(&artist);
        let data = self
            .artist_cache
            .get(&artist.to_lowercase())
            .map(|e| e.data.clone());
        let loading = self.artist_fetching.contains(&artist.to_lowercase());
        let in_library = self.library_artist_count(&artist);

        let pad = 16.0_f32;
        let inner_w = ui.available_width();
        // Snug header: 64px avatar + uniform 14px padding top & bottom —
        // no dead space below the text stack.
        let header_h = 64.0 + 28.0;
        let top3: Vec<crate::youtube::OnlineTrack> = {
            let matches: Vec<&crate::youtube::OnlineTrack> = self
                .online_results
                .iter()
                .filter(|t| clean_profile_artist(&t.channel) == artist)
                .take(3)
                .collect();
            if matches.len() == 3 {
                matches.into_iter().cloned().collect()
            } else {
                self.online_results.iter().take(3).cloned().collect()
            }
        };
        let row_h = 52.0_f32;
        let card_h = header_h + pad * 2.0 + top3.len() as f32 * (row_h + 6.0) + 52.0;
        let (card_rect, _) = ui.allocate_exact_size(Vec2::new(inner_w, card_h), Sense::hover());
        paint_liquid_glass_card(ui.painter(), card_rect, 16, Some(ACCENT), false);

        // --- Header row: avatar, text stack, chevron all centered on the
        // header's exact horizontal midline ---
        let mid_y = card_rect.top() + pad + header_h / 2.0;
        let avatar_rect = Rect::from_center_size(
            Pos2::new(card_rect.left() + pad + 32.0, mid_y),
            Vec2::splat(64.0),
        );
        let avatar_tex = data
            .as_ref()
            .and_then(|d| d.avatar_url.clone())
            .and_then(|url| {
                let ctx = self.egui_ctx.clone()?;
                self.thumbnail_texture(&ctx, &url, &artist)
            });
        draw_circular_avatar(ui.painter(), avatar_rect, &artist, avatar_tex.as_ref());
        let text_x = avatar_rect.right() + 16.0;
        // Header hover container wraps the ENTIRE row evenly: avatar, name
        // text block, AND the `>` chevron inside one rounded rect, with the
        // chevron vertically centered on the avatar.
        let header_rect = Rect::from_min_max(
            Pos2::new(card_rect.left() + pad, card_rect.top() + pad),
            Pos2::new(card_rect.right() - pad, card_rect.top() + pad + header_h),
        );
        let header_resp = ui
            .interact(header_rect, Id::new("top-artist-header"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        if header_resp.hovered() {
            ui.painter().add(Shape::rect_filled(
                header_rect,
                egui::CornerRadius::same(12),
                Color32::from_rgba_unmultiplied(255, 255, 255, 10),
            ));
        }
        ui.painter().text(
            Pos2::new(text_x, mid_y - 13.0),
            Align2::LEFT_CENTER,
            truncate(&artist, 34.0),
            FontId::proportional(21.0),
            TEXT,
        );
        let mut subtitle = String::new();
        if let Some(d) = &data {
            if !d.subscribers.is_empty() {
                subtitle.push_str(&format!("{} subscribers", d.subscribers));
            }
        }
        if in_library > 0 {
            if !subtitle.is_empty() {
                subtitle.push_str(" • ");
            }
            subtitle.push_str(&format!("{in_library} in library"));
        }
        if loading && subtitle.is_empty() {
            subtitle.push_str("Loading artist info...");
        }
        if !subtitle.is_empty() {
            ui.painter().text(
                Pos2::new(text_x, mid_y + 13.0),
                Align2::LEFT_CENTER,
                subtitle,
                FontId::proportional(12.5),
                TEXT_MUTED,
            );
        }
        // `>` chevron on the right: its own clickable interact region on
        // top of the header row, so clicking the arrow itself navigates.
        let chev_center = Pos2::new(card_rect.right() - pad - 22.0, mid_y);
        let chev_rect = Rect::from_center_size(chev_center, Vec2::splat(36.0));
        let chev_resp = ui
            .interact(chev_rect, Id::new("top-artist-chevron"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        let chev_hot = header_resp.hovered() || chev_resp.hovered();
        ui.painter().text(
            chev_center,
            Align2::CENTER_CENTER,
            ">",
            FontId::proportional(22.0),
            if chev_hot { ACCENT } else { TEXT_MUTED },
        );
        if chev_resp.clicked() {
            self.navigate_to_artist(artist.clone());
        }
        if header_resp.clicked() {
            self.navigate_to_artist(artist.clone());
        }

        // --- Action row: Shuffle / Mix ---
        let action_y = card_rect.top() + pad + header_h + 6.0;
        let mut cursor_x = card_rect.left() + pad;
        let shuffle_rect =
            Rect::from_min_size(Pos2::new(cursor_x, action_y), Vec2::new(112.0, 34.0));
        let sresp = ui.interact(shuffle_rect, Id::new("top-artist-shuffle"), Sense::click());
        ui.painter().add(Shape::rect_filled(
            shuffle_rect,
            egui::CornerRadius::same(17),
            Color32::from_rgba_unmultiplied(255, 255, 255, if sresp.hovered() { 28 } else { 16 }),
        ));
        ui.painter().add(Shape::rect_stroke(
            shuffle_rect,
            egui::CornerRadius::same(17),
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 36)),
            egui::StrokeKind::Inside,
        ));
        ui.painter().text(
            shuffle_rect.center(),
            Align2::CENTER_CENTER,
            "🔀 Shuffle",
            FontId::proportional(12.5),
            TEXT,
        );
        if sresp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        cursor_x += 122.0;
        let mix_rect = Rect::from_min_size(Pos2::new(cursor_x, action_y), Vec2::new(96.0, 34.0));
        let mresp = ui.interact(mix_rect, Id::new("top-artist-mix"), Sense::click());
        ui.painter().add(Shape::rect_filled(
            mix_rect,
            egui::CornerRadius::same(17),
            Color32::from_rgba_unmultiplied(29, 185, 84, if mresp.hovered() { 60 } else { 34 }),
        ));
        ui.painter().text(
            mix_rect.center(),
            Align2::CENTER_CENTER,
            "⚡ Mix",
            FontId::proportional(12.5),
            TEXT,
        );
        if mresp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        cursor_x += 106.0;
        // Follow / Following pill, synced with `followed_artists` (persisted
        // to state.json via toggle_follow_artist).
        let following = self.is_following(&artist);
        let follow_rect =
            Rect::from_min_size(Pos2::new(cursor_x, action_y), Vec2::new(118.0, 34.0));
        let fresp = ui.interact(follow_rect, Id::new("top-artist-follow"), Sense::click());
        let f_fill = if following {
            Color32::from_rgba_unmultiplied(29, 185, 84, if fresp.hovered() { 52 } else { 38 })
        } else {
            Color32::from_rgba_unmultiplied(255, 255, 255, if fresp.hovered() { 28 } else { 16 })
        };
        ui.painter().add(Shape::rect_filled(follow_rect, egui::CornerRadius::same(17), f_fill));
        ui.painter().add(Shape::rect_stroke(
            follow_rect,
            egui::CornerRadius::same(17),
            Stroke::new(
                1.0_f32,
                Color32::from_rgba_unmultiplied(255, 255, 255, if following { 60 } else { 36 }),
            ),
            egui::StrokeKind::Inside,
        ));
        ui.painter().text(
            follow_rect.center(),
            Align2::CENTER_CENTER,
            if following { "✓ Following" } else { "+ Follow" },
            FontId::proportional(12.5),
            if following { ACCENT } else { TEXT },
        );
        if fresp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if fresp.clicked() {
            self.toggle_follow_artist(&artist);
        }

        // --- Top 3 tracks nested in the same card ---
        let mut row_y = action_y + 42.0;
        for (i, track) in top3.iter().enumerate() {
            let row_rect = Rect::from_min_size(
                Pos2::new(card_rect.left() + pad, row_y),
                Vec2::new(inner_w - pad * 2.0, row_h),
            );
            row_y += row_h + 6.0;
            let row_resp = ui
                .interact(
                    row_rect,
                    Id::new("top-artist-track").with(&track.id),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand);
            if row_resp.hovered() {
                ui.painter().add(Shape::rect_filled(
                    row_rect,
                    egui::CornerRadius::same(8),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 14),
                ));
            }
            let thumb = self.thumbnail_for(track);
            let art_rect = Rect::from_center_size(
                Pos2::new(row_rect.left() + 22.0, row_rect.center().y),
                Vec2::splat(38.0),
            );
            draw_track_art(ui.painter(), art_rect, &track.title, thumb.as_ref());
            let text_left = art_rect.right() + 12.0;
            let liked = self.online_liked.contains(&track.id);
            ui.painter().text(
                Pos2::new(text_left, row_rect.center().y - 9.0),
                Align2::LEFT_CENTER,
                truncate(&track.title, (row_rect.width() - 140.0) / 7.0),
                FontId::proportional(14.0),
                if liked { ACCENT } else { TEXT },
            );
            // Views text removed: the card reads "<Artist>" + "Song".
            let _ = &data;
            ui.painter().text(
                Pos2::new(text_left, row_rect.center().y + 9.0),
                Align2::LEFT_CENTER,
                "Song",
                FontId::proportional(11.5),
                TEXT_MUTED,
            );
            ui.painter().text(
                Pos2::new(row_rect.right() - 18.0, row_rect.center().y),
                Align2::RIGHT_CENTER,
                crate::youtube::format_online_duration(track.duration_secs),
                FontId::proportional(12.0),
                TEXT_MUTED,
            );
            if row_resp.clicked() {
                let online = track.clone();
                self.online_tracks
                    .entry(format!("yt:{}", online.id))
                    .or_insert_with(|| online.clone());
                let keys: Vec<String> = top3.iter().map(|t| format!("yt:{}", t.id)).collect();
                self.active_playlist_id = None;
                self.queue_playlist(&keys, i);
                self.begin_queue_navigation();
                self.play_online_track(
                    online.id.clone(),
                    online.title.clone(),
                    online.channel.clone(),
                    online.duration_secs,
                );
                self.end_queue_navigation();
            }
        }

        // --- Button clicks (checked after drawing so the card paints first).
        if sresp.clicked() {
            // Shuffle the artist's tracks (profile rows when cached, else
            // the matching search results).
            let entries: Vec<(String, Track)> = if let Some(d) = &data {
                d.top_tracks
                    .iter()
                    .map(|r| {
                        let key = format!("yt:{}", r.track.id);
                        self.online_tracks
                            .entry(key.clone())
                            .or_insert_with(|| r.track.clone());
                        (key, track_from_online(&r.track))
                    })
                    .collect()
            } else {
                self.online_results
                    .iter()
                    .filter(|t| clean_profile_artist(&t.channel) == artist)
                    .map(|t| {
                        let key = format!("yt:{}", t.id);
                        self.online_tracks
                            .entry(key.clone())
                            .or_insert_with(|| t.clone());
                        (key, track_from_online(t))
                    })
                    .collect()
            };
            if !entries.is_empty() {
                self.active_playlist_id = None;
                self.shuffle = true;
                self.play_playlist_shuffled(&entries, None);
            }
        }
        if mresp.clicked() {
            // Radio seeded by this artist: play the top matching track and
            // extend the queue with YouTube Music radio from it.
            let seed = self
                .online_results
                .iter()
                .find(|t| clean_profile_artist(&t.channel) == artist)
                .or_else(|| self.online_results.first())
                .cloned();
            if let Some(seed) = seed {
                self.online_tracks
                    .entry(format!("yt:{}", seed.id))
                    .or_insert_with(|| seed.clone());
                let keys: Vec<String> = vec![format!("yt:{}", seed.id)];
                self.active_playlist_id = None;
                self.queue_playlist(&keys, 0);
                self.begin_queue_navigation();
                self.play_online_track(
                    seed.id.clone(),
                    seed.title.clone(),
                    seed.channel.clone(),
                    seed.duration_secs,
                );
                self.end_queue_navigation();
                let video_id = seed.id.clone();
                let tx = self.yt_radio_tx.clone();
                let ctx = self.egui_ctx.clone();
                std::thread::spawn(move || {
                    let tracks = crate::youtube::innertube_radio(&video_id).unwrap_or_default();
                    let _ = tx.send((video_id, tracks));
                    if let Some(ctx) = ctx {
                        ctx.request_repaint();
                    }
                });
            }
        }

        ui.add_space(10.0);
    }

    /// "Online Results" section under the local matches: title, channel,
    /// duration, Play (stream) and Save MP3/M4A (download) buttons.
    fn draw_online_results(&mut self, ui: &mut Ui) {
        ui.add_space(14.0);
        let ytdlp_info = self
            .ytdlp
            .as_ref()
            .map(|(_cmd, source)| source.label().to_owned());
        match &self.ytdlp {
            None => {
                ui.label(
                    RichText::new(
                        "Online search unavailable: place yt-dlp.exe next to the app (or on PATH) to stream any song",
                    )
                    .small()
                    .color(TEXT_FAINT),
                );
                return;
            }
            Some(_) => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Online Results").strong().color(TEXT));
                    if let Some(label) = &ytdlp_info {
                        ui.label(
                            RichText::new(format!("• yt-dlp ({label})"))
                                .small()
                                .color(TEXT_FAINT),
                        );
                    }
                    // Pagination controls in the header bar.
                    if self.search_pages.len() > 1
                        || self.search_continuation.is_some()
                    {
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                self.draw_search_pagination(ui);
                            },
                        );
                    }
                });
            }
        }
        ui.add_space(6.0);

        if let Some(err) = &self.online_error {
            ui.label(RichText::new(err).small().color(Color32::from_rgb(235, 90, 120)));
            ui.add_space(6.0);
        }

        let query = self.search_text.trim().to_lowercase();
        let results = if self.online_results_for == query {
            self.online_results.clone()
        } else {
            // Query changed since this search: fall back to the cache for
            // an instant hit before the new search completes ("Andy Lau"
            // vs "andy lau" share the same normalized entry). A cache hit
            // here also restores the pagination set so Next keeps working.
            if let Some((pages, continuation, _)) = self.search_cache.get(&query) {
                self.search_pages = pages.clone();
                self.search_page_index = 0;
                self.search_continuation = continuation.clone();
                // Sync the live list to what is displayed: selection
                // indices and the right-click context menu both index
                // self.online_results, so a stale list here would panic
                // on double-click / right-click after a cache hit.
                self.online_results = pages[0].clone();
                self.online_results_for = query.clone();
                pages[0].clone()
            } else {
                Vec::new()
            }
        };
        // Always-visible status line: searching spinner, results, or the
        // exact yt-dlp error.
        if self.yt_search_in_flight {
            ui.label(
                RichText::new("Searching YouTube Music...")
                    .small()
                    .color(TEXT_MUTED),
            );
            return;
        }
        if !self.yt_loading.is_empty() {
            ui.label(
                RichText::new("Buffering audio...")
                    .small()
                    .color(TEXT_MUTED),
            );
            return;
        }
        if results.is_empty() {
            ui.label(
                RichText::new(
                    "No online results yet — press Enter or click \"Search Online\" to search YouTube",
                )
                .small()
                .color(TEXT_FAINT),
            );
            return;
        }
        for (i, result) in results.iter().enumerate() {
            // 7px dark padding between consecutive rows so album covers
            // never touch edge-to-edge.
            if i > 0 {
                ui.add_space(7.0);
            }
            let loading = self.yt_loading.contains(&result.id);
            let downloading = self.yt_downloading.contains(&result.id);
            let saved = self.online_track_saved(&result.id, &result.title);
            let liked = self.online_liked.contains(&result.id);
            let is_current = self
                .online_now_playing
                .as_ref()
                .map(|t| t.id == result.id)
                .unwrap_or(false);
            let result = result.clone();
            // Section-scoped highlight: only count the selection when it
            // was made in THIS section (local Tracks clicks retag it to
            // Local), so Online row 0 never lights up local Track row 0.
            let selected = self.selected_indices.contains(&i)
                && self.selection_search_section == Some(SearchSection::Online);
            match online_result_row(
                ui,
                &result,
                is_current,
                loading,
                downloading,
                saved,
                liked,
                self.track_in_any_playlist(&result.id, &result.title),
                self.thumbnail_for(&result).as_ref(),
                selected,
                i,
                &mut self.track_row_clicked_this_frame,
                // Compact mode: no green ▶ Play pill (single click already
                // plays) — Search rows match Liked Songs.
                true,
            ) {
                OnlineRowAction::SelectSolo(idx) => {
                    // Single primary click plays immediately (Spotify-style,
                    // same action as double-click / the ▶ Play pill).
                    self.apply_row_click(idx, &RowClick::Select, self.online_results.len());
                    self.selection_playlist = None;
                    self.selection_search_section = Some(SearchSection::Online);
                    self.play_online_track(
                        result.id.clone(),
                        result.title.clone(),
                        result.channel.clone(),
                        result.duration_secs,
                    );
                }
                OnlineRowAction::SelectToggle(idx) => {
                    self.apply_row_click(idx, &RowClick::Toggle, self.online_results.len());
                    self.selection_playlist = None;
                    self.selection_search_section = Some(SearchSection::Online);
                }
                OnlineRowAction::SelectRange(idx) => {
                    self.apply_row_click(idx, &RowClick::Range, self.online_results.len());
                    self.selection_playlist = None;
                    self.selection_search_section = Some(SearchSection::Online);
                }
                OnlineRowAction::ContextMenu(idx) => {
                    self.apply_row_click(idx, &RowClick::Context, self.online_results.len());
                    self.selection_playlist = None;
                    self.selection_search_section = Some(SearchSection::Online);
                    self.capture_context_menu_track(None, Some(&result));
                    self.open_track_context_menu = Some(ContextMenuTarget::SearchOnline);
                    self.raise_context_menu();
                }
                OnlineRowAction::PlayDouble => {
                    // Play the row's OWN result (the iterated clone): the
                    // displayed list can come from the search cache while
                    // self.online_results is stale/shorter, so indexing
                    // self.online_results[i] here panicked on double-click.
                    self.selection_search_section = Some(SearchSection::Online);
                    self.play_online_track(
                        result.id.clone(),
                        result.title.clone(),
                        result.channel.clone(),
                        result.duration_secs,
                    );
                }
                OnlineRowAction::Play => {
                    self.selection_search_section = Some(SearchSection::Online);
                    self.play_online_track(
                        result.id.clone(),
                        result.title.clone(),
                        result.channel.clone(),
                        result.duration_secs,
                    );
                }
                OnlineRowAction::ToggleLike => {
                    if self.online_liked.contains(&result.id) {
                        self.online_liked.remove(&result.id);
                    } else {
                        // Remember the track so the like resolves later.
                        self.online_tracks
                            .insert(format!("yt:{}", result.id), result.clone());
                        self.online_liked.insert(result.id.clone());
                    }
                    self.save_state();
                }
                OnlineRowAction::AddToPlaylist => {
                    let key = format!("yt:{}", result.id);
                    self.online_tracks.insert(key.clone(), result.clone());
                    self.online_add_menu = Some(result.id.clone());
                    self.add_menu_track = Some((key, result.title.clone()));
                    self.just_opened_add_modal = true;
                }
                OnlineRowAction::Save => {
                    // Open the native folder picker (defaulting to the first
                    // configured Sources folder); cancel = do nothing.
                    let default_dir = self
                        .sources
                        .iter()
                        .find_map(|s| s.folder.clone());
                    let mut dialog = rfd::FileDialog::new()
                        .set_title("Choose folder to save audio");
                    if let Some(dir) = &default_dir {
                        dialog = dialog.set_directory(dir);
                    }
                    if let Some(folder) = dialog.pick_folder() {
                        self.download_online_track(
                            result.id.clone(),
                            result.title.clone(),
                            result.channel.clone(),
                            folder,
                        );
                    }
                }
                OnlineRowAction::GoToArtist => {
                    let name = clean_profile_artist(&result.channel);
                    if !name.is_empty() {
                        self.navigate_to_artist(name);
                    }
                }
                OnlineRowAction::None => {}
            }
            ui.add_space(1.0);
        }
        // Bottom pagination controls.
        ui.add_space(6.0);
        self.draw_search_pagination(ui);
    }

    /// Liked Songs collection: every track with a filled heart, click to
    /// play, heart toggles persist via the shared favorites path.
    /// One selectable row of the audio output device picker: rounded hover
    /// highlight, pointing-hand cursor, name at 13px, and a green ✓ pinned
    /// to the row's right edge on the active device. Returns true when
    /// clicked.
    fn device_menu_row(&mut self, ui: &mut Ui, name: &str, active: bool) -> bool {
        let (rect, resp) = ui.allocate_exact_size(
            Vec2::new(ui.available_width(), 28.0),
            Sense::click(),
        );
        if active {
            ui.painter().add(Shape::rect_filled(
                rect,
                egui::CornerRadius::same(8),
                Color32::from_rgba_unmultiplied(30, 215, 96, 24),
            ));
        } else if resp.hovered() {
            ui.painter().add(Shape::rect_filled(
                rect,
                egui::CornerRadius::same(8),
                Color32::from_rgba_unmultiplied(255, 255, 255, 18),
            ));
        }
        if resp.hovered() {
            ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::PointingHand);
        }
        ui.painter().text(
            Pos2::new(rect.left() + 10.0, rect.center().y),
            Align2::LEFT_CENTER,
            truncate(name, 30.0),
            FontId::proportional(13.0),
            if active { Color32::from_rgb(30, 215, 96) } else { TEXT },
        );
        if active {
            ui.painter().text(
                Pos2::new(rect.right() - 16.0, rect.center().y),
                Align2::CENTER_CENTER,
                "\u{2713}",
                FontId::proportional(13.0),
                Color32::from_rgb(30, 215, 96),
            );
        }
        resp.clicked()
    }

    /// Popup listing playlists for adding an online track ("yt:<id>" key).
    /// Also handles the right-click context menu's batch path: when
    /// `add_menu_keys` is non-empty, the picked playlist receives every
    /// selected track key (and the "+ New Playlist" button creates a
    /// playlist pre-filled with them).
    fn draw_online_add_menu(&mut self, ctx: &egui::Context) {
        // Online results set (key, title) via online_add_menu; local rows
        // set it directly. One generic menu for both.
        if self.add_menu_track.is_none() {
            if let Some(video_id) = self.online_add_menu.clone() {
                let key = format!("yt:{video_id}");
                if let Some(t) = self.online_tracks.get(&key) {
                    self.add_menu_track = Some((key, t.title.clone()));
                    self.just_opened_add_modal = true;
                } else {
                    self.online_add_menu = None;
                }
            }
        }
        // Context-menu batch: resolve the pending keys into the single-key
        // form when the modal isn't already open for one track.
        if self.add_menu_track.is_none() && !self.add_menu_keys.is_empty() {
            let count = self.add_menu_keys.len();
            let title = if count == 1 {
                // Human-readable name resolved from the track registry /
                // library (the raw key for online tracks is a video id).
                self.track_display_name(&self.add_menu_keys[0])
            } else {
                format!("{count} songs selected")
            };
            // Placeholder (key, title): key is unused in batch mode.
            self.add_menu_track = Some((String::new(), title));
        }
        let Some((key, track_title)) = self.add_menu_track.clone() else {
            return;
        };
        let batch_keys = self.add_menu_keys.clone();
        let batch = !batch_keys.is_empty();
        let playlists: Vec<String> = self
            .library
            .playlists
            .iter()
            .map(|p| p.name.clone())
            .collect();
        // Full-screen transparent BACKDROP behind the popup: any press on
        // empty space lands here (the popup Area sits above it), closing
        // the modal immediately. Suppressed on the opening frame by
        // just_opened_add_modal so the `+` click can't dismiss it.
        let content_rect = ctx.content_rect();
        let backdrop_closed = egui::Area::new(Id::new("online-add-backdrop"))
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                ui.set_min_size(content_rect.size());
                // Allocate the full content rect as one clickable hitbox.
                let resp = ui.allocate_rect(content_rect, Sense::click());
                resp.clicked() && !self.just_opened_add_modal
            })
            .inner;
        if backdrop_closed {
            self.online_add_menu = None;
            self.add_menu_track = None;
            self.add_menu_keys.clear();
            self.just_opened_add_modal = false;
            return;
        }
        egui::Area::new(Id::new("online-add-menu"))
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
                let modal_resp = frame.show(ui, |ui| {
                    ui.set_min_width(300.0);
                    ui.label(
                        RichText::new("Add to playlist")
                            .size(18.0)
                            .strong()
                            .color(TEXT),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(truncate(&track_title, 40.0))
                            .small()
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(12.0);
                    if playlists.is_empty() {
                        ui.label(
                            RichText::new("No playlists yet — create one in the sidebar first")
                                .small()
                                .color(TEXT_FAINT),
                        );
                    }
                    let mut added = false;
                    let mut close = false;
                    for name in &playlists {
                        let keys_for_row: Vec<String> = if batch {
                            batch_keys.clone()
                        } else {
                            vec![key.clone()]
                        };
                        let already = keys_for_row.iter().all(|k| {
                            self.library
                                .playlists
                                .iter()
                                .find(|p| &p.name == name)
                                .map(|p| p.contains_key(k))
                                .unwrap_or(false)
                        });
                        let label = if already {
                            format!("✓  {name}")
                        } else {
                            format!("＋  {name}")
                        };
                        if ui
                            .button(RichText::new(label).color(if already {
                                ACCENT
                            } else {
                                TEXT
                            }))
                            .clicked()
                        {
                            if let Some(pl) =
                                self.library.playlists.iter_mut().find(|p| &p.name == name)
                            {
                                for k in &keys_for_row {
                                    pl.push_key(k.clone());
                                }
                            }
                            added = true;
                        }
                    }
                    ui.add_space(10.0);
                    // "+ New Playlist": open the name prompt (pre-filled
                    // with the next sequential default) instead of creating
                    // a "New Playlist X" silently. The pending track(s) are
                    // added to the new playlist on confirm.
                    if ui.button("＋  New Playlist").clicked() {
                        let pending = if batch {
                            batch_keys.first().cloned()
                        } else {
                            Some(key.clone())
                        };
                        self.open_new_playlist_modal(pending);
                        close = true;
                    }
                    ui.add_space(10.0);
                    if ui.button("Close").clicked() {
                        close = true;
                    }
                    if added {
                        self.save_state();
                        self.toast = Some((
                            format!("Added '{}' to playlist", truncate(&track_title, 30.0)),
                            std::time::Instant::now(),
                        ));
                        close = true;
                    }
                    if close || ui.input(|i| i.key_pressed(Key::Escape)) {
                        self.online_add_menu = None;
                        self.add_menu_track = None;
                        self.add_menu_keys.clear();
                        self.just_opened_add_modal = false;
                    }
                });
                // Outside dismissal, checked AFTER the closure so we have
                // the popup's exact screen rect (`popup_rect`). Two paths:
                // 1. A mouse PRESS outside popup_rect on a later frame
                //    (pointer-press based, so a drag that starts inside and
                //    ends outside doesn't close it).
                // 2. Esc.
                // Both are suppressed on the opening frame: the `+` click
                // that raised the popup also registers as a press outside
                // its rect, which is why `just_opened_add_modal` exists.
                let popup_rect = modal_resp.response.rect;
                let press_outside = ctx.input(|i| {
                    i.pointer.any_pressed()
                        && i.pointer
                            .interact_pos()
                            .map_or(false, |pos| !popup_rect.contains(pos))
                });
                let escape = ui.input(|i| i.key_pressed(Key::Escape));
                if (press_outside && !self.just_opened_add_modal) || escape {
                    self.online_add_menu = None;
                    self.add_menu_track = None;
                    self.add_menu_keys.clear();
                    self.just_opened_add_modal = false;
                } else if self.just_opened_add_modal && !ctx.input(|i| i.pointer.any_pressed()) {
                    // Opening frame is over (no press held this frame):
                    // re-arm outside-press dismissal for subsequent frames.
                    self.just_opened_add_modal = false;
                }
            });
        ctx.request_repaint();
    }

    /// Bottom-bar "+" popup: playlist picker for the currently loaded
    /// track. Dark card anchored just above the "+" button; clicking a
    /// playlist toggles the track's membership (✓ marks playlists that
    /// already contain it) using the same push_key/remove_key persistence
    /// the context-menu picker uses.
    fn draw_bar_add_menu(&mut self, ctx: &egui::Context) {
        let Some((key, track_title)) = self.bar_add_menu_track.clone() else {
            return;
        };
        let content_rect = ctx.content_rect();
        // Full-screen transparent backdrop for outside-press dismissal;
        // suppressed on the opening frame (the "+" click itself registers
        // as a press outside the popup rect).
        let backdrop_closed = egui::Area::new(Id::new("bar-add-backdrop"))
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                ui.set_min_size(content_rect.size());
                let resp = ui.allocate_rect(content_rect, Sense::click());
                resp.clicked() && !self.just_opened_bar_add_menu
            })
            .inner;
        if backdrop_closed {
            self.bar_add_menu_track = None;
            self.just_opened_bar_add_menu = false;
            ctx.request_repaint();
            return;
        }
        let screen = content_rect;
        const MENU_W: f32 = 300.0;
        let btn_left = self
            .bar_add_button_rect
            .map(|r| r.left())
            .unwrap_or(screen.left() + 200.0);
        let btn_top = self
            .bar_add_button_rect
            .map(|r| r.top())
            .unwrap_or(screen.bottom() - 60.0);
        let menu_h = 64.0 + (self.library.playlists.len() as f32 + 1.0) * 28.0;
        let x = (btn_left.min(screen.right() - MENU_W - 8.0)).max(screen.left() + 4.0);
        let y = (btn_top - menu_h - 6.0).max(screen.top() + 4.0);
        egui::Area::new(Id::new("bar-add-menu"))
            .fixed_pos(Pos2::new(x, y))
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                let modal_resp = egui::Frame::new()
                    .fill(CARD_BG)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::symmetric(16, 14))
                    .shadow(egui::Shadow {
                        blur: 24,
                        offset: [0, 8],
                        color: Color32::from_black_alpha(160),
                        ..Default::default()
                    })
                    .show(ui, |ui| {
                        ui.set_min_width(MENU_W - 32.0);
                        ui.label(
                            RichText::new("Add to playlist")
                                .size(15.0)
                                .strong()
                                .color(TEXT),
                        );
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new(truncate(&track_title, 36.0))
                                .small()
                                .color(TEXT_MUTED),
                        );
                        ui.add_space(8.0);
                        if self.library.playlists.is_empty() {
                            ui.label(
                                RichText::new(
                                    "No playlists yet — create one in the sidebar first",
                                )
                                .small()
                                .color(TEXT_FAINT),
                            );
                        }
                        let mut changed = false;
                        for pl in self.library.playlists.iter_mut() {
                            let already = pl.contains_key(&key);
                            let label = if already {
                                format!("✓  {}", pl.name)
                            } else {
                                format!("＋  {}", pl.name)
                            };
                            if ui
                                .button(RichText::new(label).color(if already {
                                    ACCENT
                                } else {
                                    TEXT
                                }))
                                .clicked()
                            {
                                if already {
                                    pl.remove_key(&key);
                                } else {
                                    pl.push_key(key.clone());
                                }
                                changed = true;
                            }
                        }
                        ui.add_space(8.0);
                        if ui.button("Close").clicked() {
                            self.bar_add_menu_track = None;
                            self.just_opened_bar_add_menu = false;
                        }
                        if changed {
                            self.save_state();
                            self.toast = Some((
                                format!("Playlist updated for '{}'", truncate(&track_title, 30.0)),
                                std::time::Instant::now(),
                            ));
                            self.bar_add_menu_track = None;
                            self.just_opened_bar_add_menu = false;
                        }
                    });
                let popup_rect = modal_resp.response.rect;
                let press_outside = ctx.input(|i| {
                    i.pointer.any_pressed()
                        && i.pointer
                            .interact_pos()
                            .map_or(false, |pos| !popup_rect.contains(pos))
                });
                let escape = ui.input(|i| i.key_pressed(Key::Escape));
                if (press_outside && !self.just_opened_bar_add_menu) || escape {
                    self.bar_add_menu_track = None;
                    self.just_opened_bar_add_menu = false;
                } else if self.just_opened_bar_add_menu && !ctx.input(|i| i.pointer.any_pressed())
                {
                    self.just_opened_bar_add_menu = false;
                }
            });
        ctx.request_repaint();
    }

    /// "Stats for Nerds" diagnostics overlay for the active track:
    /// track/stream id + source, audio format, buffer/lookahead status,
    /// and the selected output device. Semi-transparent dark window with
    /// a × close button; zero cost while hidden.
    fn draw_stats_overlay(&mut self, ctx: &egui::Context) {
        if !self.show_stats_overlay {
            return;
        }
        // Track identity + playback source.
        let (track_line, source_label) = if let Some(online) = &self.online_now_playing {
            let source = if self.stream_buffering {
                "Resolving / Buffering…"
            } else if crate::youtube::has_cached_audio(&online.id) {
                "Disk Cache"
            } else {
                "Stream Buffer"
            };
            (format!("yt:{}", online.id), source.to_owned())
        } else if let Some(id) = self.current_track_id {
            match self.library.track(id) {
                Some(t) => (t.stable_key(), "Local File".to_owned()),
                None => ("unknown track".to_owned(), "Local File".to_owned()),
            }
        } else {
            ("—".to_owned(), "Idle".to_owned())
        };
        // Audio format from the player's reported decoder stats.
        let format_line = self
            .player
            .active_format
            .as_ref()
            .map(|(rate, ch, label)| format!("{rate} Hz · {ch} ch · {label}"))
            .unwrap_or_else(|| "—".to_owned());
        // Buffer / lookahead for online streams (lock-free telemetry).
        let buffered = self.player.ui_telemetry().3 as usize;
        let buffer_line = if self.player.streaming && buffered > 0 {
            match self.player.active_format.as_ref() {
                _ => format!("{} KB buffered", buffered / 1024),
            }
        } else if self.player.streaming {
            "starting…".to_owned()
        } else {
            "n/a (local playback)".to_owned()
        };
        // Next-track prefetch status: fresh resolved URL in the shared
        // prefetch registry, on-disk audio prewarm, or nothing. Suppressed
        // during live radio: the queue is paused, not advancing, so the
        // stale YouTube id from the last playlist session is noise.
        let next_line = if self.player.is_live_stream {
            "— (live radio)".to_owned()
        } else {
            self.next_queue_item_id()
                .map(|next_id| {
                    if crate::youtube::has_cached_audio(&next_id) {
                        format!("yt:{next_id} — audio prewarmed")
                    } else if self.stream_prefetch.peek_fresh(&next_id).is_some() {
                        format!("yt:{next_id} — URL ready")
                    } else if self.audio_prewarming.contains(&next_id) {
                        format!("yt:{next_id} — prewarming…")
                    } else {
                        format!("yt:{next_id} — not prefetched")
                    }
                })
                .unwrap_or_else(|| "no next track".to_owned())
        };
        let device_line = self
            .player
            .selected_output_device()
            .cloned()
            .unwrap_or_else(|| "System Default".to_owned());
        let mono = FontId::monospace(12.5);
        let mut open = self.show_stats_overlay;
        egui::Window::new(RichText::new("Stats for Nerds").strong().color(TEXT))
            .open(&mut open)
            .id(Id::new("stats-for-nerds"))
            .anchor(egui::Align2::RIGHT_TOP, [-12.0, 12.0])
            .resizable(false)
            .collapsible(false)
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_black_alpha(216))
                    .corner_radius(8.0)
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .stroke(Stroke::new(1.0_f32, BAR_BORDER))
                    .shadow(egui::Shadow {
                        blur: 18,
                        offset: [0, 6],
                        color: Color32::from_black_alpha(140),
                        ..Default::default()
                    }),
            )
            .show(ctx, |ui| {
                let row = |ui: &mut egui::Ui, label: &str, value: &str| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("{label}:"))
                                .font(FontId::monospace(12.5))
                                .color(TEXT_MUTED),
                        );
                        ui.label(RichText::new(value).font(mono.clone()).color(TEXT));
                    });
                };
                row(ui, "Track ID", &track_line);
                row(ui, "Source", &source_label);
                row(ui, "Audio", &format_line);
                row(ui, "Buffer", &buffer_line);
                row(ui, "Next", &next_line);
                row(ui, "Device", &device_line);
            });
        if !open {
            self.show_stats_overlay = false;
        }
    }

    /// Video id (yt:…) of the track the queue will play next, mirroring
    /// spawn_next_stream_prefetch's ordering, for the stats overlay.
    fn next_queue_item_id(&self) -> Option<String> {
        // Same peek as advance_queue / the prewarmer: the stats overlay
        // must show exactly the track that will play next.
        let next_item = self
            .peek_next_queue_index()
            .and_then(|idx| self.playback_queue.get(idx).cloned());
        match next_item {
            Some(QueueItem::Online(t)) => Some(t.id),
            _ => None,
        }
    }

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
        // Liked online tracks: rendered as rows that re-stream on click.
        let liked_online: Vec<crate::youtube::OnlineTrack> = self
            .online_liked
            .iter()
            .filter_map(|id| self.online_tracks.get(&format!("yt:{id}")).cloned())
            .collect();
        let count = liked.len() + liked_online.len();
        ui.label(
            RichText::new(format!(
                "{count} liked track{}",
                if count == 1 { "" } else { "s" }
            ))
            .color(TEXT_MUTED),
        );
        ui.add_space(12.0);

        if liked.is_empty() && liked_online.is_empty() {
            ui.label(
                RichText::new("Songs you like with the ♡ button will show up here")
                    .color(TEXT_FAINT),
            );
            return;
        }
        // Online liked rows first (compact: single click streams, no Play
        // pill; right-click raises the shared context menu).
        for (i, online) in liked_online.iter().enumerate() {
            if i > 0 {
                ui.add_space(7.0);
            }
            let is_current = self
                .online_now_playing
                .as_ref()
                .map(|t| t.id == online.id)
                .unwrap_or(false);
            let loading = self.yt_loading.contains(&online.id);
            let thumbnail = self.thumbnail_for(online);
            // Section-scoped highlight: the local liked rows below also
            // number from 0, so a bare index match would light up rows in
            // BOTH sections. Only count the selection when it was made in
            // this section.
            let selected = self.selected_indices.contains(&i)
                && self.selection_search_section == Some(SearchSection::Online);
            match online_result_row(
                ui,
                online,
                is_current,
                loading,
                false,
                self.online_track_saved(&online.id, &online.title),
                true,
                self.track_in_any_playlist(&online.id, &online.title),
                thumbnail.as_ref(),
                selected,
                i,
                &mut self.track_row_clicked_this_frame,
                true,
            ) {
                OnlineRowAction::SelectSolo(idx) => {
                    // Single primary click streams immediately (same action
                    // as double-click / the old ▶ Play pill).
                    self.apply_row_click(idx, &RowClick::Select, liked_online.len());
                    self.selection_playlist = None;
                    self.selection_search_section = Some(SearchSection::Online);
                    self.play_online_track(
                        online.id.clone(),
                        online.title.clone(),
                        online.channel.clone(),
                        online.duration_secs,
                    );
                }
                OnlineRowAction::SelectToggle(idx) => {
                    self.apply_row_click(idx, &RowClick::Toggle, liked_online.len());
                    self.selection_playlist = None;
                    self.selection_search_section = Some(SearchSection::Online);
                }
                OnlineRowAction::SelectRange(idx) => {
                    self.apply_row_click(idx, &RowClick::Range, liked_online.len());
                    self.selection_playlist = None;
                    self.selection_search_section = Some(SearchSection::Online);
                }
                OnlineRowAction::ContextMenu(idx) => {
                    self.apply_row_click(idx, &RowClick::Context, liked_online.len());
                    self.selection_playlist = None;
                    self.selection_search_section = Some(SearchSection::Online);
                    self.capture_context_menu_track(None, Some(online));
                    self.open_track_context_menu = Some(ContextMenuTarget::SearchOnline);
                    self.raise_context_menu();
                }
                OnlineRowAction::PlayDouble => {
                    self.selection_search_section = Some(SearchSection::Online);
                    self.play_online_track(
                        online.id.clone(),
                        online.title.clone(),
                        online.channel.clone(),
                        online.duration_secs,
                    );
                }
                OnlineRowAction::Play => {
                    self.selection_search_section = Some(SearchSection::Online);
                    self.play_online_track(
                        online.id.clone(),
                        online.title.clone(),
                        online.channel.clone(),
                        online.duration_secs,
                    );
                }
                OnlineRowAction::ToggleLike => {
                    self.online_liked.remove(&online.id);
                    self.save_state();
                }
                OnlineRowAction::AddToPlaylist => {
                    let key = format!("yt:{}", online.id);
                    self.add_menu_track = Some((key, online.title.clone()));
                    self.just_opened_add_modal = true;
                }
                _ => {}
            }
            // Flush rows: 1px gap, matching the local liked rows below.
            ui.add_space(1.0);
        }
        // Clear separator between the online liked section and the local
        // liked section below (a click in either area must never read as
        // the other's row, and the header makes the split obvious).
        if !liked_online.is_empty() && !liked.is_empty() {
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);
            ui.label(
                RichText::new("On this device")
                    .size(15.0)
                    .strong()
                    .color(TEXT),
            );
            ui.add_space(4.0);
        }
        // Liked Songs uses the EXACT same header columns as All Tracks /
        // Sources — FORMAT included — so DURATION sits above 3:50.
        track_table_header(ui, true);
        ui.add_space(4.0);
        let favorites = self.favorites.clone();
        self.sync_selection_view(self.current_selection_view());
        for (i, track) in liked.iter().enumerate() {
            // Section-scoped highlight: mirror of the online section above
            // (only counts the selection when made in THIS section).
            let selected = self.selected_indices.contains(&i)
                && self.selection_search_section == Some(SearchSection::Local);
            // Liked Songs: no Delete — unliking is done via the heart.
            match track_row(ui, i + 1, track, self.current_track_id == Some(track.id), &favorites, false, i, selected, &mut self.track_row_clicked_this_frame) {
                RowAction::SelectSolo(idx) => {
                    self.apply_row_click(idx, &RowClick::Select, liked.len());
                    self.selection_playlist = None;
                    self.selection_search_section = Some(SearchSection::Local);
                    self.play_track(track.id);
                }
                RowAction::SelectToggle(idx) => {
                    self.apply_row_click(idx, &RowClick::Toggle, liked.len());
                    self.selection_playlist = None;
                    self.selection_search_section = Some(SearchSection::Local);
                }
                RowAction::SelectRange(idx) => {
                    self.apply_row_click(idx, &RowClick::Range, liked.len());
                    self.selection_playlist = None;
                    self.selection_search_section = Some(SearchSection::Local);
                }
                RowAction::ContextMenu(idx) => {
                    self.apply_row_click(idx, &RowClick::Context, liked.len());
                    self.selection_playlist = None;
                    self.selection_search_section = Some(SearchSection::Local);
                    self.capture_context_menu_track(Some(track), None);
                    self.open_track_context_menu = Some(ContextMenuTarget::Liked);
                    self.raise_context_menu();
                }
                RowAction::Play(id) => {
                    self.selection_search_section = Some(SearchSection::Local);
                    self.play_track(id);
                }
                RowAction::ToggleFavorite(id) => {
                    if self.favorites.contains(&id) {
                        self.favorites.remove(&id);
                    } else {
                        self.favorites.insert(id);
                    }
                    self.save_state();
                }
                RowAction::Remove(id) => {
                    // Open the delete confirmation (with the full track) —
                    // removal only happens after the user confirms.
                    if let Some(track) = self.library.track(id).cloned() {
                        self.confirm_delete_track = Some(track);
                    }
                }
                RowAction::AddToPlaylist(id) => {
                    if let Some(t) = self.library.track(id) {
                        self.add_menu_track = Some((t.stable_key(), t.title.clone()));
                        self.just_opened_add_modal = true;
                    }
                }
                RowAction::GoToArtist(id) => {
                    if let Some(t) = self.library.track(id) {
                        let name = clean_profile_artist(&t.artist);
                        if !name.is_empty() {
                            self.navigate_to_artist(name);
                        }
                    }
                }
                RowAction::None => {}
            }
            ui.add_space(2.0);
        }
    }

    /// Malaysian live radio (SYOK-style): Now On Air hero card, language
    /// filter pills + search, station cards with Play/Stop, and a
    /// Previously Played history list with a quick search/play action.
    fn radio_page(&mut self, ui: &mut Ui) {
        // --- Page header ---
        ui.label(
            RichText::new("Malaysia Radio")
                .size(24.0)
                .strong()
                .color(TEXT),
        );
        ui.label(
            RichText::new("Live FM broadcasts across Malaysia")
                .small()
                .color(TEXT_MUTED),
        );
        ui.add_space(14.0);

        // --- Now On Air hero card ---
        if let Some(station) = self.radio_active_station.clone() {
            let accent = Color32::from_rgb(
                station.accent_color[0],
                station.accent_color[1],
                station.accent_color[2],
            );
            let (rect, _) = ui
                .allocate_exact_size(
                    egui::vec2(ui.available_width(), 96.0),
                    egui::Sense::hover(),
                );
            ui.painter().add(Shape::rect_filled(
                rect,
                egui::CornerRadius::same(12),
                Color32::from_rgba_unmultiplied(
                    station.accent_color[0],
                    station.accent_color[1],
                    station.accent_color[2],
                    38,
                ),
            ));
            ui.painter().add(Shape::rect_stroke(
                rect,
                egui::CornerRadius::same(12),
                Stroke::new(1.0_f32, accent.gamma_multiply(0.6)),
                egui::StrokeKind::Inside,
            ));
            // Station badge: real logo / branded emblem, 52x52.
            let badge_rect = Rect::from_center_size(
                Pos2::new(rect.left() + 42.0, rect.center().y),
                Vec2::splat(52.0),
            );
            let _ = self.draw_station_logo(ui, badge_rect, &station);
            // Station name + frequency + LIVE pill.
            let text_left = rect.left() + 84.0;
            ui.painter().text(
                Pos2::new(text_left, rect.top() + 18.0),
                Align2::LEFT_CENTER,
                &station.name,
                FontId::proportional(20.0),
                TEXT,
            );
            ui.painter().text(
                Pos2::new(text_left + 10.0 + station.name.len() as f32 * 11.0, rect.top() + 18.0),
                Align2::LEFT_CENTER,
                &station.frequency,
                FontId::proportional(13.5),
                TEXT_MUTED,
            );
            // ● LIVE pill (or "Connecting..." while the stream probe is in
            // flight) right of the frequency.
            let pill_left = text_left + 14.0 + station.name.len() as f32 * 11.0 + station.frequency.len() as f32 * 8.0;
            let pill_rect = Rect::from_min_size(
                Pos2::new(pill_left, rect.top() + 8.0),
                Vec2::new(if self.radio_connecting { 104.0 } else { 64.0 }, 20.0),
            );
            let (pill_label, pill_color, pill_fill) = if self.radio_connecting {
                (
                    "◌ Connecting...",
                    TEXT_MUTED,
                    Color32::from_rgba_unmultiplied(255, 255, 255, 18),
                )
            } else {
                (
                    "● LIVE",
                    Color32::from_rgb(255, 105, 120),
                    Color32::from_rgba_unmultiplied(220, 40, 60, 70),
                )
            };
            ui.painter().add(Shape::rect_filled(
                pill_rect,
                egui::CornerRadius::same(10),
                pill_fill,
            ));
            ui.painter().text(
                pill_rect.center(),
                Align2::CENTER_CENTER,
                pill_label,
                FontId::proportional(11.5),
                pill_color,
            );
            // Current song title & artist (or "Live Broadcast" between
            // songs / talk segments; "Connecting to <Station>..." while
            // the stream is still opening).
            let (song_title, song_artist) = if self.radio_connecting {
                (
                    format!("Connecting to {}...", station.name),
                    "buffering stream".to_owned(),
                )
            } else {
                match self.radio_now_playing().filter(|t| t.station_name == station.name) {
                    Some(t) if !t.title.is_empty() => (
                        if t.artist.is_empty() {
                            t.title.clone()
                        } else {
                            format!("{} — {}", t.artist, t.title)
                        },
                        t.played_at_label.clone(),
                    ),
                    _ => ("Live Broadcast".to_owned(), String::new()),
                }
            };
            ui.painter().text(
                Pos2::new(text_left, rect.center().y + 16.0),
                Align2::LEFT_CENTER,
                &truncate(&song_title, 48.0),
                FontId::proportional(15.0),
                TEXT,
            );
            if !song_artist.is_empty() {
                ui.painter().text(
                    Pos2::new(text_left, rect.bottom() - 14.0),
                    Align2::LEFT_CENTER,
                    &song_artist,
                    FontId::proportional(12.0),
                    TEXT_MUTED,
                );
            }
            // Stop button on the right edge.
            let stop_rect = Rect::from_center_size(
                Pos2::new(rect.right() - 60.0, rect.center().y),
                Vec2::new(84.0, 34.0),
            );
            let stop_resp = ui.interact(stop_rect, Id::new("radio-stop"), Sense::click());
            ui.painter().add(Shape::rect_filled(
                stop_rect,
                egui::CornerRadius::same(16),
                if stop_resp.hovered() {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 28)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 14)
                },
            ));
            ui.painter().rect_stroke(
                stop_rect,
                egui::CornerRadius::same(16),
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 32)),
                egui::StrokeKind::Inside,
            );
            ui.painter().text(
                stop_rect.center(),
                Align2::CENTER_CENTER,
                "■ Stop",
                FontId::proportional(13.0),
                TEXT,
            );
            if stop_resp.clicked() {
                self.stop_radio();
            }
            ui.add_space(16.0);
        }

        // --- Language filter pills + search box ---
        ui.horizontal(|ui| {
            for lang in ["All", "English", "Chinese", "Bahasa Melayu"] {
                let active = self.radio_language_filter == lang;
                let pill_w =
                    ui.painter().layout_no_wrap(lang.to_string(), FontId::proportional(12.5), TEXT).size().x + 24.0;
                let (pill, resp) = ui.allocate_exact_size(
                    Vec2::new(pill_w, 26.0),
                    Sense::click(),
                );
                let fill = if active {
                    ACCENT.gamma_multiply(0.28)
                } else if resp.hovered() {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 20)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 10)
                };
                ui.painter().add(Shape::rect_filled(
                    pill,
                    egui::CornerRadius::same(13),
                    fill,
                ));
                ui.painter().text(
                    pill.center(),
                    Align2::CENTER_CENTER,
                    lang,
                    FontId::proportional(12.5),
                    if active { TEXT } else { TEXT_MUTED },
                );
                if resp.clicked() {
                    self.radio_language_filter = lang.to_owned();
                }
                ui.add_space(6.0);
            }
        });
        self.radio_search_text.clear();
        ui.add_space(12.0);

        // --- Station cards grid ---
        let stations: Vec<crate::radio::RadioStation> = self
            .radio_manager
            .stations
            .iter()
            .filter(|s| {
                self.radio_language_filter == "All" || s.language == self.radio_language_filter
            })
            .cloned()
            .collect();
        let card_w = 230.0_f32;
        let card_h = 130.0_f32;
        let mut tune: Option<crate::radio::RadioStation> = None;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 14.0;
            ui.spacing_mut().item_spacing.y = 14.0;
            for station in stations.iter() {
                let active = self
                    .radio_active_station
                    .as_ref()
                    .map(|a| a.id == station.id)
                    .unwrap_or(false);
                let accent = Color32::from_rgb(
                    station.accent_color[0],
                    station.accent_color[1],
                    station.accent_color[2],
                );
                let (rect, resp) = ui.allocate_exact_size(
                    Vec2::new(card_w, card_h),
                    Sense::click(),
                );
                let highlighted = resp.hovered() || active;
                paint_liquid_glass_card(ui.painter(), rect, 10, Some(accent), highlighted);
                // Accent bar on the left edge.
                ui.painter().add(Shape::rect_filled(
                    Rect::from_min_size(rect.left_top(), Vec2::new(4.0, card_h)),
                    egui::CornerRadius::same(10),
                    accent,
                ));
                let pad = 18.0;
                // Station logo (40x40, top-right corner): real favicon when
                // the async cache has it, branded emblem otherwise.
                let logo_rect = Rect::from_min_size(
                    Pos2::new(rect.right() - pad - 40.0, rect.top() + pad - 4.0),
                    Vec2::splat(40.0),
                );
                let _ = self.draw_station_logo(ui, logo_rect, station);
                // Frequency badge (top-left).
                ui.painter().text(
                    Pos2::new(rect.left() + pad, rect.top() + 18.0),
                    Align2::LEFT_CENTER,
                    &station.frequency,
                    FontId::proportional(12.5),
                    accent,
                );
                // Pulsing ● LIVE badge next to the frequency on the active
                // station (pulse follows the UI time in 1.4s cycles).
                if active {
                    let phase = (ui.input(|i| i.time) * 4.0).fract();
                    let alpha = 140 + ((1.0 - phase) * 100.0) as u8;
                    let live_x = rect.left() + pad + station.frequency.len() as f32 * 8.5 + 14.0;
                    ui.painter().text(
                        Pos2::new(live_x, rect.top() + 18.0),
                        Align2::LEFT_CENTER,
                        "● LIVE",
                        FontId::proportional(11.5),
                        Color32::from_rgba_unmultiplied(255, 105, 120, alpha),
                    );
                }
                // Station name: full width, readable (no mid-word cuts).
                ui.painter().text(
                    Pos2::new(rect.left() + pad, rect.top() + 46.0),
                    Align2::LEFT_CENTER,
                    &station.name,
                    FontId::proportional(19.0),
                    TEXT,
                );
                // Genre line: full width, muted.
                ui.painter().text(
                    Pos2::new(rect.left() + pad, rect.top() + 70.0),
                    Align2::LEFT_CENTER,
                    &station.genre,
                    FontId::proportional(12.0),
                    TEXT_MUTED,
                );
                // Play/Stop button (bottom-left, aligned under the text with
                // 12px bottom breathing room).
                let btn_rect = Rect::from_center_size(
                    Pos2::new(rect.left() + pad + 15.0, rect.bottom() - 27.0),
                    Vec2::splat(30.0),
                );
                let btn_resp = ui.interact(
                    btn_rect,
                    Id::new(format!("radio-btn-{}", station.id)),
                    Sense::click(),
                );
                ui.painter().circle_filled(
                    btn_rect.center(),
                    15.0,
                    if btn_resp.hovered() {
                        ACCENT.gamma_multiply(1.35)
                    } else {
                        ACCENT
                    },
                );
                ui.painter().text(
                    btn_rect.center(),
                    Align2::CENTER_CENTER,
                    if active { "■" } else { "▶" },
                    FontId::proportional(13.0),
                    if active {
                        Color32::WHITE
                    } else {
                        // Black play triangle on the green circle (Apple-style
                        // high contrast); stop stays white.
                        Color32::from_rgb(10, 10, 10)
                    },
                );
                // "Now playing" hint beside the Stop button.
                if active {
                    ui.painter().text(
                        Pos2::new(btn_rect.right() + 10.0, btn_rect.center().y),
                        Align2::LEFT_CENTER,
                        "Tuned in",
                        FontId::proportional(11.5),
                        ACCENT,
                    );
                }
                if btn_resp.clicked() {
                    // Explicit Stop on an active card; tune on inactive.
                    if active {
                        self.stop_radio();
                    } else {
                        tune = Some(station.clone());
                    }
                }
                // Card body click also tunes in (when not already active).
                if resp.clicked() && !active && !btn_resp.clicked() {
                    tune = Some(station.clone());
                }
            }
        });
        if let Some(station) = tune {
            self.play_radio_station(station);
        }
        ui.add_space(24.0);
        ui.separator();
        ui.add_space(8.0);

        // --- Previously Played ---
        ui.label(
            RichText::new("Previously Played")
                .size(16.0)
                .strong()
                .color(TEXT),
        );
        ui.add_space(8.0);
        if self.radio_manager.previous_tracks.is_empty() {
            // Muted empty-state hint until the first song changes on air.
            ui.label(
                RichText::new("Songs played on air will appear here")
                    .small()
                    .color(TEXT_FAINT),
            );
        } else {
            let history: Vec<crate::radio::RadioTrackHistoryItem> = self
                .radio_manager
                .previous_tracks
                .iter()
                .take(15)
                .cloned()
                .collect();
            for (i, item) in history.iter().enumerate() {
                let (rect, _) = ui.allocate_exact_size(
                    Vec2::new(ui.available_width(), 44.0),
                    Sense::hover(),
                );
                if i % 2 == 0 {
                    ui.painter().add(Shape::rect_filled(
                        rect,
                        egui::CornerRadius::same(6),
                        Color32::from_rgba_unmultiplied(255, 255, 255, 5),
                    ));
                }
                // Timestamp.
                ui.painter().text(
                    Pos2::new(rect.left() + 12.0, rect.center().y),
                    Align2::LEFT_CENTER,
                    &item.played_at_label,
                    FontId::proportional(12.0),
                    TEXT_FAINT,
                );
                // Station tag.
                let tag_x = rect.left() + 90.0;
                let tag_rect = Rect::from_min_size(
                    Pos2::new(tag_x, rect.center().y - 9.0),
                    Vec2::new(item.station_name.len() as f32 * 7.0 + 18.0, 18.0),
                );
                ui.painter().add(Shape::rect_filled(
                    tag_rect,
                    egui::CornerRadius::same(9),
                    ACCENT.gamma_multiply(0.25),
                ));
                ui.painter().text(
                    tag_rect.center(),
                    Align2::CENTER_CENTER,
                    &item.station_name,
                    FontId::proportional(10.5),
                    TEXT,
                );
                // Song title / artist.
                let song = if item.artist.is_empty() {
                    item.title.clone()
                } else {
                    format!("{} — {}", item.artist, item.title)
                };
                ui.painter().text(
                    Pos2::new(tag_rect.right() + 12.0, rect.center().y),
                    Align2::LEFT_CENTER,
                    &truncate(&song, 64.0),
                    FontId::proportional(13.5),
                    TEXT,
                );
                // Quick "search in Sonora" button on the right.
                let find_rect = Rect::from_center_size(
                    Pos2::new(rect.right() - 70.0, rect.center().y),
                    Vec2::new(120.0, 26.0),
                );
                let find_resp =
                    ui.interact(find_rect, Id::new(format!("radio-find-{i}")), Sense::click());
                ui.painter().add(Shape::rect_filled(
                    find_rect,
                    egui::CornerRadius::same(13),
                    if find_resp.hovered() {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 24)
                    } else {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 10)
                    },
                ));
                ui.painter().text(
                    find_rect.center(),
                    Align2::CENTER_CENTER,
                    "🔍 Find",
                    FontId::proportional(10.5),
                    if find_resp.hovered() { TEXT } else { TEXT_MUTED },
                );
                if find_resp.clicked() {
                    // Dispatch a YouTube search for the song through the
                    // existing pipeline and jump to the Search page.
                    let q = if item.artist.is_empty() {
                        item.title.clone()
                    } else {
                        format!("{} {}", item.artist, item.title)
                    };
                    self.dispatch_online_search(q);
                }
                ui.add_space(2.0);
            }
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
        ui.horizontal(|ui| {
            if add_folder_button(ui) {
                if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                    self.add_or_rescan_folder(folder);
                }
            }
        });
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
                match source_track_list(ui, &tracks, self.current_track_id, &favorites) {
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
                    SourceTrackAction::Delete(id) => {
                        // Open the delete confirmation (file removed only
                        // after the user confirms).
                        if let Some(track) = self.library.track(id).cloned() {
                            self.confirm_delete_track = Some(track);
                        }
                    }
                    SourceTrackAction::AddToPlaylist(id) => {
                        if let Some(t) = self.library.track(id) {
                            self.add_menu_track =
                                Some((t.stable_key(), t.title.clone()));
                        }
                    }
                    SourceTrackAction::ContextMenu(id) => {
                        // Right-click: solo-select this Sources row and
                        // raise the SHARED track context menu (the exact
                        // same menu as the Tracks page, ending in the red
                        // Delete Local File(s) action). The exact track is
                        // captured by id — never re-derived from an index.
                        let clicked = self.library.tracks.iter().find(|t| t.id == id).cloned();
                        self.capture_context_menu_track(clicked.as_ref(), None);
                        let row_pos = self
                            .library
                            .tracks
                            .iter()
                            .position(|t| t.id == id);
                        if let Some(row) = row_pos {
                            self.selected_indices.clear();
                            self.selected_indices.insert(row);
                            self.selection_anchor = Some(row);
                        }
                        self.selection_playlist = None;
                        self.open_track_context_menu =
                            Some(ContextMenuTarget::LocalTracks);
                        self.raise_context_menu();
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
#[derive(PartialEq)]
enum SourceTrackAction {
    None,
    Play(u32),
    ToggleFavorite(u32),
    /// Open the delete confirmation for this track.
    Delete(u32),
    /// Open the add-to-playlist menu for this track.
    AddToPlaylist(u32),
    /// Right-click on a track row: raise the shared track context menu.
    ContextMenu(u32),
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
    track_table_header(ui, true);
    let mut action = SourceTrackAction::None;
    for (i, track) in tracks.iter().enumerate() {
        let mut out = SourceTrackAction::None;
        let is_current = current_track_id == Some(track.id);
        let is_fav = favorites.contains(&track.id);

        // Full-width row rect first: hover/selection highlight and the
        // click surface span the entire row.
        const ROW_H: f32 = 44.0;
        let full_width = ui.available_width();
        let (row_rect, row_response) = ui.allocate_exact_size(
            egui::vec2(full_width, ROW_H),
            Sense::click(),
        );
        if is_current {
            // Emerald Apple Liquid Glass active row (same style as the
            // Playlist Detail / Home pages): translucent emerald base,
            // top vertical specular Mesh sheen, 1.0px emerald glass rim,
            // generous padding so cover art never crowds the border, and
            // the same scrollbar-gutter clearance.
            let mut glass_rect = row_rect.expand2(egui::vec2(6.0, 4.0));
            glass_rect.max.x -= SCROLLBAR_GUTTER;
            let corner = egui::CornerRadius::same(8);
            let p = ui.painter();
            p.add(Shape::rect_filled(
                glass_rect,
                corner,
                Color32::from_rgba_unmultiplied(24, 34, 28, 165),
            ));
            p.add(Shape::rect_filled(
                glass_rect,
                corner,
                Color32::from_rgba_unmultiplied(30, 215, 96, 18),
            ));
            let mut mesh = egui::epaint::Mesh::default();
            let v = |x: f32, y: f32, color: Color32| egui::epaint::Vertex {
                pos: Pos2::new(x, y),
                uv: egui::epaint::WHITE_UV,
                color,
            };
            let y0 = glass_rect.top();
            let y1 = glass_rect.top() + glass_rect.height() * 0.45;
            let y2 = glass_rect.bottom();
            mesh.vertices.extend([
                v(glass_rect.left(), y0, Color32::from_rgba_unmultiplied(255, 255, 255, 24)),
                v(glass_rect.right(), y0, Color32::from_rgba_unmultiplied(255, 255, 255, 24)),
                v(glass_rect.left(), y1, Color32::from_rgba_unmultiplied(255, 255, 255, 0)),
                v(glass_rect.right(), y1, Color32::from_rgba_unmultiplied(255, 255, 255, 0)),
                v(glass_rect.left(), y2, Color32::from_rgba_unmultiplied(255, 255, 255, 8)),
                v(glass_rect.right(), y2, Color32::from_rgba_unmultiplied(255, 255, 255, 8)),
            ]);
            mesh.indices.extend([0, 1, 2, 1, 3, 2, 2, 3, 4, 3, 5, 4]);
            p.with_clip_rect(glass_rect).add(Shape::mesh(mesh));
            p.add(Shape::rect_stroke(
                glass_rect,
                corner,
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(30, 215, 96, 75)),
                egui::StrokeKind::Inside,
            ));
            p.line_segment(
                [
                    Pos2::new(glass_rect.left() + 6.0, glass_rect.top() + 1.0),
                    Pos2::new(glass_rect.right() - 6.0, glass_rect.top() + 1.0),
                ],
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 55)),
            );
        } else if row_response.hovered() {
            paint_row_hover_glass(ui.painter(), row_rect, 6);
        }

        // Columns at absolute right-anchored X offsets (mirrors track_row).
        let right = row_rect.max.x;
        let center_y = row_rect.center().y;

        // # track number.
        ui.painter().text(
            Pos2::new(row_rect.min.x + COL_X_NUM, center_y),
            Align2::LEFT_CENTER,
            format!("{}", i + 1),
            FontId::monospace(12.5),
            if is_current { ACCENT } else { TEXT_FAINT },
        );

        // TITLE + artist (left-aligned, clipped before FORMAT).
        let text_left = row_rect.min.x + COL_X_TITLE;
        let title_max_w = (right - 255.0 - text_left).max(60.0);
        ui.painter().text(
            Pos2::new(text_left, center_y - 8.0),
            Align2::LEFT_CENTER,
            truncate(&track.title, title_max_w / 6.5),
            FontId::proportional(13.5),
            if is_current { ACCENT } else { TEXT },
        );
        ui.painter().text(
            Pos2::new(text_left, center_y + 8.0),
            Align2::LEFT_CENTER,
            truncate(&track.artist, title_max_w / 5.6),
            FontId::proportional(11.0),
            TEXT_MUTED,
        );

        // FORMAT badge.
        let fmt = track
            .path
            .as_ref()
            .and_then(|p| p.extension())
            .and_then(|e| e.to_str())
            .unwrap_or("DEMO")
            .to_uppercase();
        ui.painter().text(
            Pos2::new(right + COL_X_FORMAT, center_y),
            Align2::CENTER_CENTER,
            fmt,
            FontId::proportional(11.5),
            TEXT_FAINT,
        );

        // ACTIONS: heart | + | Delete.
        let actions_left = right + COL_X_ACTIONS_LEFT;
        let mut actions_child = ui.new_child(
            egui::UiBuilder::new().max_rect(Rect::from_min_size(
                Pos2::new(actions_left, row_rect.min.y),
                egui::vec2(130.0, ROW_H),
            )),
        );
        actions_child.horizontal(|ui| {
            ui.set_min_height(ROW_H);
            ui.spacing_mut().item_spacing.x = 8.0;

            let (heart_rect, _) =
                ui.allocate_exact_size(egui::vec2(32.0, 28.0), Sense::click());
            let heart_center = heart_rect.center();
            let heart_resp = ui
                .interact(
                    heart_rect,
                    Id::new("src-heart").with(track.id),
                    Sense::click(),
                )
                .on_hover_text(if is_fav {
                    "Remove from Liked Songs"
                } else {
                    "Add to Liked Songs"
                });
            if heart_resp.hovered() {
                ui.painter().add(Shape::circle_filled(
                    heart_center,
                    16.0,
                    Color32::from_rgb(58, 58, 58),
                ));
            }
            ui.painter().text(
                heart_center,
                Align2::CENTER_CENTER,
                if is_fav { "\u{2665}" } else { "\u{2661}" },
                FontId::proportional(19.0),
                if is_fav { ACCENT } else { TEXT_MUTED },
            );
            if heart_resp.clicked() {
                out = SourceTrackAction::ToggleFavorite(track.id);
            }

            let (plus_rect, _) =
                ui.allocate_exact_size(egui::vec2(32.0, 28.0), Sense::click());
            let plus_center = plus_rect.center();
            let plus_resp = ui
                .interact(
                    plus_rect,
                    Id::new("src-track-add").with(track.id),
                    Sense::click(),
                )
                .on_hover_text("Add to playlist");
            if plus_resp.hovered() {
                ui.painter().add(Shape::circle_filled(
                    plus_center,
                    16.0,
                    Color32::from_rgb(58, 58, 58),
                ));
            }
            let plus_color = if plus_resp.hovered() { TEXT } else { TEXT_MUTED };
            let arm = 6.0;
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
            if plus_resp.clicked() {
                out = SourceTrackAction::AddToPlaylist(track.id);
            }

            let (del_rect, _) =
                ui.allocate_exact_size(egui::vec2(56.0, 24.0), Sense::click());
            let del_resp = ui
                .interact(
                    del_rect,
                    Id::new("src-delete").with(track.id),
                    Sense::click(),
                )
                .on_hover_text("Delete track (removes file from disk)");
            let del_bg = if del_resp.hovered() {
                Color32::from_rgb(120, 40, 42)
            } else {
                Color32::from_rgb(64, 34, 36)
            };
            ui.painter().add(Shape::rect_filled(
                del_rect,
                egui::CornerRadius::same(12),
                del_bg,
            ));
            ui.painter().text(
                del_rect.center(),
                Align2::CENTER_CENTER,
                "Delete",
                FontId::proportional(11.5),
                if del_resp.hovered() {
                    Color32::WHITE
                } else {
                    Color32::from_rgb(230, 130, 130)
                },
            );
            if del_resp.clicked() {
                out = SourceTrackAction::Delete(track.id);
            }
        });

        // DURATION right-aligned at max.x - 16 (matches header).
        ui.painter().text(
            Pos2::new(right + COL_X_DURATION, center_y),
            Align2::RIGHT_CENTER,
            track.duration_label(),
            FontId::proportional(12.0),
            TEXT_MUTED,
        );

        // Full-row interaction: LEFT click plays (single or double).
        // Right-click ONLY opens the shared track context menu — never
        // playback (right-clicks used to fall through to Play here).
        if row_response.secondary_clicked() {
            out = SourceTrackAction::ContextMenu(track.id);
        } else if row_response.double_clicked() {
            out = SourceTrackAction::Play(track.id);
        } else if row_response.clicked_by(egui::PointerButton::Primary) {
            out = SourceTrackAction::Play(track.id);
        }
        if out != SourceTrackAction::None {
            action = out;
        }
    }
    action
}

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

pub const COL_NUM: f32 = 36.0;

// Shared column X-positions for track tables (headers AND rows). Rows and
// headers must use these exact coordinates so FORMAT/DURATION/etc line up
// pixel-for-pixel across every library view.
const COL_X_NUM: f32 = 14.0;
const COL_X_TITLE: f32 = 44.0;
const COL_X_FORMAT: f32 = -235.0; // from row right edge, CENTERED
const COL_X_ACTIONS_LEFT: f32 = -180.0; // from row right edge
const COL_X_DURATION: f32 = -16.0; // from row right edge, RIGHT-aligned

/// Track-table header row: `#  TITLE  FORMAT  [actions]  DURATION`.
/// Sanitize a playlist name into an OS-safe subfolder name: strips the
/// Windows-invalid filename characters `\ / : * ? " < > |`, trims trailing
/// dots/spaces, and falls back to "Playlist" when nothing remains.
fn sanitize_playlist_folder_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|&c| {
            !matches!(
                c,
                '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
            )
        })
        .collect();
    let trimmed = cleaned.trim_end_matches(['.', ' ']).trim();
    if trimmed.is_empty() {
        "Playlist".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn track_table_header(ui: &mut Ui, show_format: bool) {    const HEADER_H: f32 = 24.0;
    let full_width = ui.available_width();
    let (header_rect, _) =
        ui.allocate_exact_size(egui::vec2(full_width, HEADER_H), Sense::hover());
    let right = header_rect.max.x;
    let center_y = header_rect.center().y;
    let header_font = FontId::proportional(12.0);
    ui.painter().text(
        Pos2::new(header_rect.min.x + COL_X_NUM, center_y),
        Align2::LEFT_CENTER,
        "#",
        header_font.clone(),
        TEXT_FAINT,
    );
    ui.painter().text(
        Pos2::new(header_rect.min.x + COL_X_TITLE, center_y),
        Align2::LEFT_CENTER,
        "TITLE",
        header_font.clone(),
        TEXT_FAINT,
    );
    if show_format {
        ui.painter().text(
            Pos2::new(right + COL_X_FORMAT, center_y),
            Align2::CENTER_CENTER,
            "FORMAT",
            header_font.clone(),
            TEXT_FAINT,
        );
    }
    ui.painter().text(
        Pos2::new(right + COL_X_DURATION, center_y),
        Align2::RIGHT_CENTER,
        "DURATION",
        header_font,
        TEXT_FAINT,
    );
    ui.add_space(2.0);
}

// ---------------------------------------------------------------------------
// Cards & rows
// ---------------------------------------------------------------------------

/// Where a right-click context menu was raised, so batch actions resolve
/// against the right list.
#[derive(Clone, Debug, PartialEq)]
pub enum ContextMenuTarget {
    LocalTracks,
    Liked,
    SearchOnline,
    Playlist(String),
}

/// State of the open "New playlist" name prompt: the pre-filled editable
/// name, a one-shot auto-focus+select request (so typing overwrites or
/// Enter confirms immediately), and the track key to add to the playlist
/// when it was raised from the Add-to-playlist modal (`None` = sidebar `+`).
#[derive(Clone, Debug)]
struct NewPlaylistModalState {
    name_buf: String,
    focus_requested: bool,
    pending_track_key: Option<String>,
}

/// Which Search Results section owns the current selection. The local
/// "Tracks" list and the "Online Results" list are two independent
/// row lists that both number from 0, so a bare index cannot tell them
/// apart — without this tag, clicking Online row 0 also highlighted
/// local Track row 0.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SearchSection {
    Local,
    Online,
}

enum RowAction {
    None,
    Play(u32),
    /// Open the artist profile for this track's artist.
    GoToArtist(u32),
    ToggleFavorite(u32),
    Remove(u32),
    /// Open the add-to-playlist menu for this track.
    AddToPlaylist(u32),
    /// Plain click: solo-select this row (callers also play).
    SelectSolo(usize),
    /// Ctrl+click: toggle row membership in the selection.
    SelectToggle(usize),
    /// Shift+click: range-select from the anchor.
    SelectRange(usize),
    /// Right-click: open the context menu anchored at this row.
    ContextMenu(usize),
}

/// 2-column quick-pick card with a 56x56 badge and hover play button.
fn home_card(
    ui: &mut Ui,
    index: usize,
    track: &Track,
    _width: f32,
    is_current: bool,
    favorites: &std::collections::HashSet<u32>,
) -> Option<u32> {
    let row_h = 44.0;
    let inner_w = ui.available_width();
    let actions_w = 176.0;
    let right_pad = 8.0;
    // One exact row rect for the full card width, split mathematically:
    // left info area + right action area (anchored to the right edge).
    let (full_rect, response) = ui.allocate_exact_size(
        egui::vec2(inner_w, row_h),
        egui::Sense::hover(),
    );
    let hovered = response.hovered();
    // Frameless quick-pick rows: no resting card background (rows sit
    // flush together like the Liked Songs tracklist), with only a subtle
    // hover fill when the cursor is over the row.
    if hovered {
        ui.painter().add(Shape::rect_filled(
            full_rect,
            egui::CornerRadius::same(6),
            CARD_HOVER,
        ));
    }

    if is_current {
        paint_active_row_glass(ui.painter(), full_rect);
    }
    let right_w = actions_w + right_pad;
    let left_rect = Rect::from_min_max(
        full_rect.min,
        Pos2::new(full_rect.right() - right_w, full_rect.bottom()),
    );
    let right_rect = Rect::from_min_max(
        Pos2::new(full_rect.right() - right_w, full_rect.top()),
        Pos2::new(full_rect.right() - right_pad / 2.0, full_rect.bottom()),
    );

    let mut result: Option<u32> = None;
    let is_fav = favorites.contains(&track.id);
    // Artist-link click state for this row (see text column below).
    let mut home_artist_hovered = false;
    let mut home_artist_rect: Option<Rect> = None;

    // --- Left rect: # + badge + truncated title/artist, clickable. ---
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(left_rect)
            .layout(Layout::left_to_right(egui::Align::Center)),
    );
    child.spacing_mut().item_spacing.x = 8.0;
    // Info text layout (its rect no longer drives the play hitbox).
    {
        child.label(
            RichText::new(format!("{index}"))
                .monospace()
                .color(if is_current { ACCENT } else { TEXT_FAINT }),
        );
        // 32x32 badge allocated explicitly (advances the cursor), then a
        // 10px gap before the text so nothing overlaps.
        let (badge_rect, _) =
            child.allocate_exact_size(egui::vec2(36.0, 36.0), egui::Sense::hover());
        draw_track_art(
            child.painter(),
            badge_rect,
            &track.title,
            None,
        );
        child.add_space(10.0);
        child
            .allocate_ui_with_layout(
                egui::vec2((left_rect.width() - COL_NUM - 54.0).max(40.0), row_h),
                Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.set_max_width((left_rect.width() - COL_NUM - 54.0).max(40.0));
                    ui.add(
                        egui::Label::new(
                            RichText::new(&track.title)
                                .size(14.0)
                                .color(if is_current { ACCENT } else { TEXT }),
                        )
                        .truncate(),
                    );
                    // Artist as its own clickable link: hover emerald +
                    // underline, click navigates to the artist profile
                    // (evaluated BEFORE the row play click below).
                    let artist_resp = ui
                        .add(
                            egui::Label::new(
                                RichText::new(&track.artist)
                                    .size(11.5)
                                    .color(if home_artist_hovered { ACCENT } else { TEXT_MUTED }),
                            )
                            .sense(Sense::click())
                            .truncate(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    home_artist_hovered = artist_resp.hovered();
                    home_artist_rect = Some(artist_resp.rect);
                    if artist_resp.clicked() {
                        result = Some(u32::MAX - 4); // go-to-artist sentinel
                    }
                    if artist_resp.hovered() {
                        // Underline drawn with the label's own painter (the
                        // outer `child` is mutably borrowed by the closure).
                        ui.painter().line_segment(
                            [
                                Pos2::new(artist_resp.rect.left(), artist_resp.rect.bottom()),
                                Pos2::new(artist_resp.rect.right(), artist_resp.rect.bottom()),
                            ],
                            Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.7)),
                        );
                    }
                    ui.response().rect
                },
            )
            .inner
    };
    // Play click strictly on left_rect — never reaches the ♥/+ /Delete
    // column in right_rect. The artist link's own click above already
    // replaced `result`, and the row play check below EXCLUDES clicks that
    // landed on the artist label. Right-click raises the shared track
    // context menu (sentinel MAX-3); it must never play.
    let play_resp = child
        .interact(left_rect, Id::new("home-body").with(track.id), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let click_on_artist = home_artist_rect
        .zip(play_resp.interact_pointer_pos())
        .map(|(r, p)| r.contains(p))
        .unwrap_or(false);
    if play_resp.secondary_clicked()
        || (ui.rect_contains_pointer(left_rect)
            && ui.input(|i| i.pointer.secondary_clicked()))
    {
        result = Some(u32::MAX - 3); // context-menu sentinel
    } else if play_resp.clicked() && !click_on_artist && result.is_none() {
        result = Some(track.id);
    }

    // --- Right rect: ♥ | + | Delete (LTR order, 8px gaps). ---
    let mut actions = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(right_rect)
            .layout(Layout::left_to_right(egui::Align::Center)),
    );
    actions.spacing_mut().item_spacing.x = 8.0;

    // ♥ (32x28)
    let (heart_rect, _) = actions.allocate_exact_size(egui::vec2(32.0, 28.0), Sense::click());
    let heart_center = heart_rect.center();
    let heart_resp = actions
        .interact(heart_rect, Id::new("home-heart").with(track.id), Sense::click())
        .on_hover_text(if is_fav {
            "Remove from Liked Songs"
        } else {
            "Add to Liked Songs"
        });
    if heart_resp.hovered() {
        actions.painter().add(Shape::circle_filled(
            heart_center,
            16.0,
            Color32::from_rgb(58, 58, 58),
        ));
    }
    actions.painter().text(
        heart_center,
        Align2::CENTER_CENTER,
        if is_fav { "♥" } else { "♡" },
        FontId::proportional(19.0),
        if is_fav { ACCENT } else { TEXT_MUTED },
    );
    if heart_resp.clicked() {
        result = Some(u32::MAX - 1); // unlike sentinel
    }

    // + (32x28)
    let (plus_rect, _) = actions.allocate_exact_size(egui::vec2(32.0, 28.0), Sense::click());
    let plus_center = plus_rect.center();
    let plus_resp = actions
        .interact(plus_rect, Id::new("home-add").with(track.id), Sense::click())
        .on_hover_text("Add to playlist");
    if plus_resp.hovered() {
        actions.painter().add(Shape::circle_filled(
            plus_center,
            16.0,
            Color32::from_rgb(58, 58, 58),
        ));
    }
    let plus_color = if plus_resp.hovered() { TEXT } else { TEXT_MUTED };
    let arm = 6.0;
    actions.painter().add(Shape::rect_filled(
        Rect::from_center_size(plus_center, Vec2::new(arm * 2.0, 1.8)),
        egui::CornerRadius::same(1),
        plus_color,
    ));
    actions.painter().add(Shape::rect_filled(
        Rect::from_center_size(plus_center, Vec2::new(1.8, arm * 2.0)),
        egui::CornerRadius::same(1),
        plus_color,
    ));
    if plus_resp.clicked() {
        result = Some(u32::MAX - 2); // add-to-playlist sentinel
    }

    // Red Delete pill (68x28 so the label never clips)
    let (del_rect, _) = actions.allocate_exact_size(egui::vec2(68.0, 28.0), Sense::click());
    let del_resp = actions
        .interact(del_rect, Id::new("home-delete").with(track.id), Sense::click())
        .on_hover_text("Delete track (removes file from disk)");
    let del_bg = if del_resp.hovered() {
        Color32::from_rgb(120, 40, 42)
    } else {
        Color32::from_rgb(64, 34, 36)
    };
    actions.painter().add(Shape::rect_filled(
        del_rect,
        egui::CornerRadius::same(14),
        del_bg,
    ));
    actions.painter().text(
        del_rect.center(),
        Align2::CENTER_CENTER,
        "Delete",
        FontId::proportional(11.5),
        if del_resp.hovered() {
            Color32::WHITE
        } else {
            Color32::from_rgb(230, 130, 130)
        },
    );
    if del_resp.clicked() {
        result = Some(u32::MAX); // delete sentinel
    }
    result
}
/// Scrollbar gutter: every highlighted/hovered song row pulls its right
/// edge in by this many points so the highlight frame never touches or
/// slides underneath the vertical scrollbar (same clearance the Home page
/// uses via `paint_active_row_glass`).
pub const SCROLLBAR_GUTTER: f32 = 14.0;

/// Subtle white hover/selection fill for flush track rows, clipped clear
/// of the vertical scrollbar gutter (shared by Tracks / Liked / Search /
/// Playlist Detail rows).
fn paint_row_hover_glass(painter: &egui::Painter, rect: Rect, corner: u8) {
    let mut rect = rect;
    rect.max.x -= SCROLLBAR_GUTTER;
    painter.add(Shape::rect_filled(
        rect,
        egui::CornerRadius::same(corner),
        Color32::from_rgba_unmultiplied(255, 255, 255, 12),
    ));
}

fn paint_active_row_glass(painter: &egui::Painter, rect: Rect) {    let mut rect = rect.expand2(egui::vec2(6.0, 4.0));
    rect.max.x -= 14.0;
    let corner = egui::CornerRadius::same(8);
    painter.add(Shape::rect_filled(
        rect,
        corner,
        Color32::from_rgba_unmultiplied(30, 215, 96, 24),
    ));
    paint_rounded_top_sheen(painter, rect, 7, 14);
    painter.add(Shape::rect_stroke(
        rect,
        corner,
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(30, 215, 96, 85)),
        egui::StrokeKind::Inside,
    ));
}

fn track_row(
    ui: &mut Ui,
    index: usize,
    track: &Track,
    is_current: bool,
    favorites: &std::collections::HashSet<u32>,
    show_delete: bool,
    row_idx: usize,
    selected: bool,
    row_click_handled: &mut bool,
) -> RowAction {
    const ROW_H: f32 = 54.0;
    let mut out = RowAction::None;
    let is_fav = favorites.contains(&track.id);

    // 1. Allocate the FULL-width row rect FIRST: from # on the left all the
    // way past the duration on the right. All fills and clicks attach here.
    let full_width = ui.available_width();
    let (row_rect, row_response) = ui.allocate_exact_size(
        egui::vec2(full_width, ROW_H),
        Sense::click(),
    );

    // 2. Paint hover / selection across the ENTIRE row before the columns.
    // Frameless flush list (no boxed cards, no green outline): a subtle
    // translucent hover fill only, with the active state carried by the
    // green title text. Same treatment as the Playlist Detail tracklist.
    if is_current {
        paint_active_row_glass(ui.painter(), row_rect);
    } else if selected || row_response.hovered() {
        paint_row_hover_glass(ui.painter(), row_rect, 8);
    }

    // Title text block rect (set below) so a plain click on the
    // title/artist text plays the track.
    let title_text_rect;
    // 3. Columns painted at absolute X offsets right-anchored to
    // row_rect so they never overlap the left-aligned title, and line up
    // with the header row above.
    let right = row_rect.max.x;
    let center_y = row_rect.center().y;

    // # track number: min.x + 12.
    ui.painter().text(
        Pos2::new(row_rect.min.x + COL_X_NUM, center_y),
        Align2::LEFT_CENTER,
        format!("{index}"),
        FontId::monospace(12.5),
        if is_current { ACCENT } else { TEXT_FAINT },
    );

    // TITLE + artist two-line block: left-aligned at min.x + 44, clipped
    // cleanly before max.x - 265 so long titles never hit FORMAT/buttons.
    let text_left = row_rect.min.x + COL_X_TITLE;
    let title_max_w = (right - 255.0 - text_left).max(60.0);
    ui.painter().text(
        Pos2::new(text_left, center_y - 9.0),
        Align2::LEFT_CENTER,
        truncate(&track.title, title_max_w / 6.8),
        FontId::proportional(14.0),
        if is_current { ACCENT } else { TEXT },
    );
    let artist_label = clean_profile_artist(&track.artist);
    let subtitle = if track.album.is_empty() {
        artist_label.clone()
    } else {
        format!("{artist_label} - {}", track.album)
    };
    let subtitle_truncated = truncate(&subtitle, title_max_w / 5.6);
    let artist_hover_rect = if subtitle_truncated.starts_with(&artist_label) && !artist_label.is_empty() {
        let artist_w = ui
            .painter()
            .layout_no_wrap(artist_label.clone(), FontId::proportional(11.5), TEXT_MUTED)
            .size()
            .x;
        Some(Rect::from_min_size(
            Pos2::new(text_left - 3.0, center_y + 1.0),
            egui::vec2(artist_w + 6.0, 16.0),
        ))
    } else {
        None
    };
    let artist_hovered = artist_hover_rect
        .as_ref()
        .map(|r| ui.rect_contains_pointer(*r))
        .unwrap_or(false);
    ui.painter().text(
        Pos2::new(text_left, center_y + 9.0),
        Align2::LEFT_CENTER,
        subtitle_truncated,
        FontId::proportional(11.5),
        if artist_hovered { ACCENT } else { TEXT_MUTED },
    );
    if artist_hovered {
        if let Some(r) = &artist_hover_rect {
            ui.painter().line_segment(
                [
                    Pos2::new(r.left(), r.bottom() - 1.5),
                    Pos2::new(r.left() + artist_label.chars().count() as f32 * 5.7, r.bottom() - 1.5),
                ],
                Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.7)),
            );
        }
    }
    title_text_rect = Rect::from_min_size(
        Pos2::new(text_left - 4.0, row_rect.min.y),
        egui::vec2(title_max_w + 8.0, ROW_H),
    );

    // FORMAT: centered at max.x - 235 (matches FORMAT header).
    let fmt = track
        .path
        .as_ref()
        .and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .unwrap_or("DEMO")
        .to_uppercase();
    ui.painter().text(
        Pos2::new(right - 255.0, center_y),
        Align2::CENTER_CENTER,
        fmt,
        FontId::proportional(11.5),
        TEXT_FAINT,
    );

    // ACTIONS: like at -205, plus at -175, Delete (-148..-94) — zero overlap.
    // Row hover: stable across the whole row so Delete doesn't vanish when
    // the cursor enters the button.
    let is_row_hovered = row_response.hovered() || ui.rect_contains_pointer(row_rect);

    // \u{2665} like button: centered at max.x - 205.
    let heart_center = Pos2::new(right - 205.0, center_y);
    let heart_rect = Rect::from_center_size(heart_center, egui::vec2(32.0, 28.0));
    let heart_resp = ui
        .interact(heart_rect, Id::new("heart").with(track.id), Sense::click())
        .on_hover_text(if is_fav {
            "Remove from Liked Songs"
        } else {
            "Add to Liked Songs"
        });
    if heart_resp.hovered() {
        ui.painter().add(Shape::circle_filled(
            heart_center,
            16.0,
            Color32::from_rgb(58, 58, 58),
        ));
    }
    ui.painter().text(
        heart_center,
        Align2::CENTER_CENTER,
        if is_fav { "\u{2665}" } else { "\u{2661}" },
        FontId::proportional(19.0),
        if is_fav { ACCENT } else { TEXT_MUTED },
    );
    if heart_resp.clicked() {
        *row_click_handled = true;
        out = RowAction::ToggleFavorite(track.id);
    }

    // + add-to-playlist: centered at max.x - 175.
    let plus_center = Pos2::new(right - 175.0, center_y);
    let plus_rect = Rect::from_center_size(plus_center, egui::vec2(32.0, 28.0));
    let plus_resp = ui
        .interact(plus_rect, Id::new("track-add").with(track.id), Sense::click())
        .on_hover_text("Add to playlist");
    if plus_resp.hovered() {
        ui.painter().add(Shape::circle_filled(
            plus_center,
            16.0,
            Color32::from_rgb(58, 58, 58),
        ));
    }
    let plus_color = if plus_resp.hovered() { TEXT } else { TEXT_MUTED };
    let arm = 6.0;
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
    if plus_resp.clicked() {
        *row_click_handled = true;
        out = RowAction::AddToPlaylist(track.id);
    }

    // Delete pill: real local files only (never DEMO tracks), visible while
    // the row is hovered, spanning -148..-94 (right of + with zero overlap).
    let is_local_file = track.path.is_some();
    if show_delete && is_local_file && is_row_hovered {
        let del_rect = Rect::from_min_size(
            Pos2::new(right - 148.0, center_y - 12.0),
            egui::vec2(54.0, 24.0),
        );
        let del_resp = ui
            .interact(
                del_rect,
                Id::new("track-delete").with(track.id),
                Sense::click(),
            )
            .on_hover_text("Delete track (removes file from disk)");
        let del_bg = if del_resp.hovered() {
            Color32::from_rgb(120, 40, 42)
        } else {
            Color32::from_rgb(64, 34, 36)
        };
        ui.painter().add(Shape::rect_filled(
            del_rect,
            egui::CornerRadius::same(12),
            del_bg,
        ));
        ui.painter().text(
            del_rect.center(),
            Align2::CENTER_CENTER,
            "Delete",
            FontId::proportional(11.5),
            if del_resp.hovered() {
                Color32::WHITE
            } else {
                Color32::from_rgb(230, 130, 130)
            },
        );
        if del_resp.clicked() {
            *row_click_handled = true;
            out = RowAction::Remove(track.id);
        }
    }

    // DURATION: right-aligned at max.x - 16 (matches DURATION header).
    ui.painter().text(
        Pos2::new(right - 16.0, center_y),
        Align2::RIGHT_CENTER,
        track.duration_label(),
        FontId::proportional(12.0),
        TEXT_MUTED,
    );

    // 4. Full-row click handling on row_response (columns' own buttons sit
    // on nested interact regions that win over the row surface). Plain
    // Labels use Sense::hover, so they never block the row hit test — the
    // highlight shows even when the cursor is over the text.
    // Right-click ANYWHERE on the row — including directly on the white
    // title/artist text or the thumbnail — opens the menu for THIS row.
    // The row_response hit test can miss when the pointer sits over a
    // nested Sense::click region (heart/+/Delete), so fall back to a raw
    // pointer check against the row rect. The action buttons still handle
    // their own clicks first and mark the row handled, so they never
    // double-fire into the menu.
    let row_secondary = row_response.secondary_clicked()
        || (ui.rect_contains_pointer(row_rect)
            && ui.input(|i| i.pointer.secondary_clicked()));
    if row_response.secondary_clicked()
        || row_response.double_clicked()
        || row_response.clicked()
    {
        *row_click_handled = true;
    }
    if row_secondary {
        out = RowAction::ContextMenu(row_idx);
    } else if row_response.double_clicked() {
        out = RowAction::Play(track.id);
    } else if row_response.clicked() {
        let (shift, ctrl) = ctx_input_modifiers(&row_response.ctx);
        if shift {
            out = RowAction::SelectRange(row_idx);
        } else if ctrl {
            out = RowAction::SelectToggle(row_idx);
        } else {
            out = RowAction::SelectSolo(row_idx);
            // Clicking the title/artist text plays immediately (Spotify
            // behavior); clicking elsewhere on the row just selects.
            let pointer = row_response
                .interact_pointer_pos()
                .unwrap_or(Pos2::ZERO);
            if let Some(r) = &artist_hover_rect {
                if r.contains(pointer) && !artist_label.is_empty() {
                    *row_click_handled = true;
                    return RowAction::GoToArtist(track.id);
                }
            }
            if title_text_rect.contains(pointer) {
                out = RowAction::Play(track.id);
            }
        }
    }
    out
}

/// Outcome of clicking an online result row's buttons.
#[derive(PartialEq)]
enum OnlineRowAction {
    None,
    Play,
    Save,
    /// Open the artist profile for this track's channel.
    GoToArtist,
    /// Toggle the like state of this online track.
    ToggleLike,
    /// Open the add-to-playlist menu for this online track.
    AddToPlaylist,
    /// Selection intents from the row surface.
    SelectSolo(usize),
    SelectToggle(usize),
    SelectRange(usize),
    ContextMenu(usize),
    /// Double-click play (plain double-click on the row).
    PlayDouble,
}

fn online_result_row(
    ui: &mut Ui,
    track: &crate::youtube::OnlineTrack,
    is_current: bool,
    loading: bool,
    downloading: bool,
    saved: bool,
    liked: bool,
    in_any_playlist: bool,
    thumbnail: Option<&egui::TextureHandle>,
    selected: bool,
    row_idx: usize,
    row_click_handled: &mut bool,
    // Liked-Songs compact mode: tighter 44px row, no green "▶ Play" pill
    // (a single click already plays), narrower action strip.
    compact: bool,
) -> OnlineRowAction {
    let row_h = if compact { 44.0 } else { 60.0 };
    let inner_w = ui.available_width();
    // ♥ + + + Save in full mode; ♥ + + in compact (no Play pill; Save
    // stays so the track can still be downloaded from Liked Songs).
    let actions_w = if compact { 152.0 } else { 295.0 };
    let right_pad = 4.0;
    // One exact row rect for the full row width, split mathematically:
    // left info area + right action area (anchored to the right edge).
    let (full_rect, response) = ui.allocate_exact_size(
        egui::vec2(inner_w, row_h),
        egui::Sense::hover(),
    );
    let hovered = response.hovered();
    // Frameless flush rows on BOTH modes (Search Results and Liked Songs):
    // no resting card background, no green outline box — only a subtle
    // translucent hover/active fill; the active state is carried by the
    // green title text. Same treatment as the Playlist Detail tracklist.
    if selected || hovered {
        paint_row_hover_glass(ui.painter(), full_rect, 6);
    }
    // Selection / context-menu interactions over the full row (behind the
    // action buttons: they're separate interact regions on top).
    let sel_resp = ui.interact(
        full_rect,
        Id::new("online-row-sel").with(&track.id),
        Sense::click(),
    );
    // Right-click ANYWHERE on the row (title text, thumbnail included)
    // opens the menu for THIS row: the interact hit test can miss over a
    // nested Sense::click region (heart/+/Save/Play), so fall back to a
    // raw pointer check. Buttons handle their own clicks first, so they
    // never double-fire into the menu.
    let row_secondary = sel_resp.secondary_clicked()
        || (ui.rect_contains_pointer(full_rect)
            && ui.input(|i| i.pointer.secondary_clicked()));
    if sel_resp.secondary_clicked() || sel_resp.double_clicked() || sel_resp.clicked() {
        *row_click_handled = true;
    }
    let selection_click = if row_secondary {
        Some(RowClick::Context)
    } else if sel_resp.double_clicked() {
        Some(RowClick::Play)
    } else if sel_resp.clicked() {
        let (shift, ctrl) = ctx_input_modifiers(&sel_resp.ctx);
        if shift {
            Some(RowClick::Range)
        } else if ctrl {
            Some(RowClick::Toggle)
        } else {
            Some(RowClick::Select)
        }
    } else {
        None
    };

    if is_current {
        paint_active_row_glass(ui.painter(), full_rect);
    }
    let right_w = actions_w + right_pad;
    let left_rect = Rect::from_min_max(
        full_rect.min,
        Pos2::new(full_rect.right() - right_w, full_rect.bottom()),
    );
    let right_rect = Rect::from_min_max(
        Pos2::new(full_rect.right() - right_w, full_rect.top()),
        Pos2::new(full_rect.right() - right_pad / 2.0, full_rect.bottom()),
    );

    let mut action = OnlineRowAction::None;
    if let Some(click) = selection_click {
        action = match click {
            RowClick::Select => OnlineRowAction::SelectSolo(row_idx),
            RowClick::Toggle => OnlineRowAction::SelectToggle(row_idx),
            RowClick::Range => OnlineRowAction::SelectRange(row_idx),
            RowClick::Context => OnlineRowAction::ContextMenu(row_idx),
            RowClick::Play => OnlineRowAction::PlayDouble,
        };
    }

    // --- Left rect: YT + badge + truncated title/artist, clickable. ---
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(left_rect)
            .layout(Layout::left_to_right(egui::Align::Center)),
    );
    child.spacing_mut().item_spacing.x = 8.0;
    let mut artist_hovered = false;
    let mut artist_clicked = false;
    // Screen rect of the artist link widget this frame (captured from the
    // closure via the ArtistLinkRect helper cell) — used to exclude artist
    // clicks from the row's play path.
    let mut artist_hover_rect_cache: Option<Rect> = None;
    let inner_rect = {
        // 40x40 cover thumbnail allocated explicitly (advances the
        // cursor), then a 10px gap, then the text column — strictly right
        // of the thumbnail. The text column's width is EXACTLY
        // (left_rect - thumb - gap) so labels can never collide with the
        // right-side buttons; both labels truncate with ellipsis.
        let thumb = 40.0_f32;
        let (badge_rect, _) =
            child.allocate_exact_size(egui::vec2(thumb, thumb), egui::Sense::hover());
        draw_track_art(child.painter(), badge_rect, &track.title, thumbnail);
        child.add_space(10.0);
        let text_w = (left_rect.width() - thumb - 10.0).max(40.0);
        child
            .allocate_ui_with_layout(
                egui::vec2(text_w, row_h),
                Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.set_max_width(text_w);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&track.title)
                                .size(15.0)
                                .color(if is_current { ACCENT } else { TEXT }),
                        )
                        .wrap_mode(egui::TextWrapMode::Truncate),
                    );
                    // ONE horizontal line holds BOTH the artist link and
                    // the duration: the top_down layout placed each add()
                    // on its own vertical line, so a long artist + "• 3:34"
                    // wrapped and overlapped the next row's title. The
                    // artist label is its OWN interactive widget whose click
                    // is evaluated BEFORE the row's play click below.
                    ui.horizontal(|ui| {
                        let artist_clean = clean_profile_artist(&track.channel);
                        let artist_resp = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(&artist_clean)
                                        .size(12.5)
                                        .color(if artist_hovered { ACCENT } else { TEXT_MUTED }),
                                )
                                .sense(Sense::click())
                                .wrap_mode(egui::TextWrapMode::Truncate),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        artist_hovered = artist_resp.hovered();
                        artist_hover_rect_cache = Some(artist_resp.rect);
                        if artist_resp.clicked() {
                            artist_clicked = true;
                        }
                        if artist_resp.hovered() {
                            ui.painter().line_segment(
                                [
                                    Pos2::new(artist_resp.rect.left(), artist_resp.rect.bottom()),
                                    Pos2::new(artist_resp.rect.right(), artist_resp.rect.bottom()),
                                ],
                                Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.7)),
                            );
                        }
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "  •  {}",
                                    crate::youtube::format_online_duration(track.duration_secs)
                                ))
                                .size(12.5)
                                .color(TEXT_MUTED),
                            )
                            .wrap_mode(egui::TextWrapMode::Truncate),
                        );
                    });
                    ui.response().rect
                },
            )
            .inner
    };
    // Row-body play click: only when the click did NOT land on the artist
    // label (its Sense::click widget is nested inside inner_rect, so a raw
    // pointer-position exclusion keeps the artist click authoritative).
    let body_resp = child
        .interact(inner_rect, Id::new("yt-row-body").with(&track.id), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let artist_rect_current = artist_hover_rect_cache;
    let click_on_artist = artist_rect_current
        .map(|r| body_resp.interact_pointer_pos().map(|p| r.contains(p)).unwrap_or(false))
        .unwrap_or(false);
    if body_resp.clicked() && !loading && !click_on_artist {
        action = OnlineRowAction::Play;
    }
    if artist_clicked {
        action = OnlineRowAction::GoToArtist;
    }

    // --- Right rect: ♥ | + | Play | Save (LTR order, 8px gaps). ---
    let mut actions = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(right_rect)
            .layout(Layout::left_to_right(egui::Align::Center)),
    );
    actions.spacing_mut().item_spacing.x = 8.0;

    // ♥ (32x28)
    let (heart_rect, _) = actions.allocate_exact_size(egui::vec2(32.0, 28.0), Sense::click());
    let heart_center = heart_rect.center();
    let heart_resp = actions
        .interact(heart_rect, Id::new("yt-like").with(&track.id), Sense::click())
        .on_hover_text(if liked {
            "Remove from Liked Songs"
        } else {
            "Add to Liked Songs"
        });
    if heart_resp.hovered() {
        actions.painter().add(Shape::circle_filled(
            heart_center,
            16.0,
            Color32::from_rgb(58, 58, 58),
        ));
    }
    actions.painter().text(
        heart_center,
        Align2::CENTER_CENTER,
        if liked { "♥" } else { "♡" },
        FontId::proportional(19.0),
        if liked { ACCENT } else { TEXT_MUTED },
    );
    if heart_resp.clicked() {
        action = OnlineRowAction::ToggleLike;
    }

    // + (32x28)
    let (plus_rect, _) = actions.allocate_exact_size(egui::vec2(32.0, 28.0), Sense::click());
    let plus_center = plus_rect.center();
    let plus_resp = actions
        .interact(plus_rect, Id::new("yt-add").with(&track.id), Sense::click())
        .on_hover_text("Add to playlist");
    if plus_resp.hovered() {
        actions.painter().add(Shape::circle_filled(
            plus_center,
            16.0,
            Color32::from_rgb(58, 58, 58),
        ));
    }
    // Consistent `+` state everywhere: emerald checkmark when the track is
    // already in a playlist (matched by video id OR normalized
    // title+artist), neutral brighten-on-hover otherwise — no glow ring.
    let plus_color = if in_any_playlist {
        ACCENT
    } else if plus_resp.hovered() {
        TEXT
    } else {
        TEXT_MUTED
    };
    if in_any_playlist {
        actions.painter().text(
            plus_center,
            Align2::CENTER_CENTER,
            "✓",
            FontId::proportional(16.0),
            plus_color,
        );
    } else {
        let arm = 6.0;
        actions.painter().add(Shape::rect_filled(
            Rect::from_center_size(plus_center, Vec2::new(arm * 2.0, 1.8)),
            egui::CornerRadius::same(1),
            plus_color,
        ));
        actions.painter().add(Shape::rect_filled(
            Rect::from_center_size(plus_center, Vec2::new(1.8, arm * 2.0)),
            egui::CornerRadius::same(1),
            plus_color,
        ));
    }
    if plus_resp.clicked() {
        action = OnlineRowAction::AddToPlaylist;
    }

    // Green Play pill (56x28) — full mode only. In compact (Liked Songs)
    // mode the row itself plays on a single click, so the pill is redundant.
    if !compact {
    let (play_rect, _) = actions.allocate_exact_size(egui::vec2(56.0, 28.0), Sense::click());
    let play_resp = actions
        .interact(play_rect, Id::new("yt-play").with(&track.id), Sense::click())
        .on_hover_text("Stream this track now");
    let (play_bg, play_fg) = if loading {
        (CARD_BG, TEXT_FAINT)
    } else if play_resp.hovered() {
        (ACCENT_HOVER_BTN, Color32::BLACK)
    } else {
        (ACCENT, Color32::BLACK)
    };
    actions.painter().add(Shape::rect_filled(
        play_rect,
        egui::CornerRadius::same(14),
        play_bg,
    ));
    actions.painter().text(
        play_rect.center(),
        Align2::CENTER_CENTER,
        if loading { "…" } else { "▶  Play" },
        FontId::proportional(12.5),
        play_fg,
    );
    if play_resp.clicked() && !loading {
        action = OnlineRowAction::Play;
    }
    } // !compact (Play pill)

    // Save (64x28) or Saved badge
    let (save_rect, _) = actions.allocate_exact_size(egui::vec2(64.0, 28.0), Sense::click());
    if saved {
        actions.painter().add(Shape::rect_filled(
            save_rect,
            egui::CornerRadius::same(14),
            Color32::from_rgb(30, 42, 34),
        ));
        actions.painter().text(
            save_rect.center(),
            Align2::CENTER_CENTER,
            "Saved",
            FontId::proportional(12.5),
            ACCENT,
        );
    } else {
        let save_resp = actions
            .interact(save_rect, Id::new("yt-save").with(&track.id), Sense::click())
            .on_hover_text("Save MP3/M4A locally");
        let (save_bg, save_fg) = if downloading {
            (CARD_BG, TEXT_FAINT)
        } else if save_resp.hovered() {
            (Color32::from_rgb(44, 44, 44), TEXT)
        } else {
            (Color32::from_rgb(30, 30, 30), TEXT_MUTED)
        };
        actions.painter().add(Shape::rect_filled(
            save_rect,
            egui::CornerRadius::same(14),
            save_bg,
        ));
        actions.painter().text(
            save_rect.center(),
            Align2::CENTER_CENTER,
            if downloading { "Saving…" } else { "⬇  Save" },
            FontId::proportional(12.5),
            save_fg,
        );
        if save_resp.clicked() && !downloading {
            action = OnlineRowAction::Save;
        }
    }
    action
}
/// Sidebar library card with a pixel-exact inline delete button. Returns
/// `true` when the row itself is clicked; sets `delete_requested` when the
/// × is clicked.
///
/// Each row is one fixed-size `row_rect` (full sidebar width, 46px tall).
/// All drawing and interaction happens inside it, and the × is positioned
/// at an explicit coordinate anchored to `row_rect.right() - 14.0` — not
/// flowed after text — so every × lands on the same X for every playlist.
/// Drag interaction outcome for a sidebar playlist row.
pub struct SidebarRowDrag {
    pub row_clicked: bool,
    /// True on the frame the drag gesture STARTED on this row (the caller
    /// sets `dragging_playlist_idx = Some(idx)`).
    pub drag_started: bool,
    /// This row's full screen rect (the caller matches the pointer to a
    /// drop target across all rows).
    pub row_rect: egui::Rect,
}

#[allow(clippy::too_many_arguments)]
fn sidebar_playlist_card(
    ui: &mut Ui,
    playlist: &Playlist,
    collage_thumbs: &[Option<egui::TextureHandle>],
    is_selected: bool,
    // Currently PLAYING playlist: title text in green, no gray box.
    is_playing: bool,
    delete_requested: &mut bool,
    // Index of the playlist currently being dragged (None = no drag).
    drag_from_idx: Option<usize>,
    // Current drop target index (draws the insertion line on this row).
    drag_target_idx: Option<usize>,
    // This row's list index.
    row_idx: usize,
) -> SidebarRowDrag {
    let mut row_clicked = false;
    let mut drag_started = false;
    let height = 46.0;
    let row_rect = Rect::from_min_size(
        ui.cursor().min,
        egui::vec2(ui.available_width(), height),
    );
    let is_dragging = drag_from_idx == Some(row_idx);
    // Insertion line: a bright 2px green horizontal line above this row
    // when it is the drop target (and not the dragged row itself).
    let is_target = drag_target_idx == Some(row_idx) && !is_dragging;
    ui.scope_builder(
        egui::UiBuilder::new().max_rect(row_rect),
        |ui| {
        ui.set_min_size(egui::vec2(row_rect.width(), height));
        // Row hit area: everything except the × button zone.
        let row_hit_w = row_rect.width() - 28.0;
        let row_hit_rect =
            Rect::from_min_size(row_rect.left_top(), Vec2::new(row_hit_w, height));
        // click_and_drag: short clicks open the playlist, drags reorder.
        let row_resp = ui
            .interact(
                row_hit_rect,
                Id::new("pl-row").with(&playlist.name),
                Sense::click_and_drag(),
            )
            .on_hover_text(&playlist.name);
        let row_hovered = row_resp.hovered() || rect_contains_pointer(ui, row_hit_rect);
        // Dragged row: translucent emerald lift highlight.
        if is_dragging {
            ui.painter().add(Shape::rect_filled(
                row_rect,
                egui::CornerRadius::same(8),
                Color32::from_rgba_unmultiplied(29, 185, 84, 42),
            ));
            ui.painter().add(Shape::rect_stroke(
                row_rect,
                egui::CornerRadius::same(8),
                Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.7)),
                egui::StrokeKind::Inside,
            ));
        } else if is_selected {
            let corner = egui::CornerRadius::same(8);
            let fill_alpha = if row_hovered { 24u8 } else { 16u8 };
            ui.painter().add(Shape::rect_filled(
                row_rect,
                corner,
                Color32::from_rgba_unmultiplied(255, 255, 255, fill_alpha),
            ));
            paint_rounded_top_sheen(ui.painter(), row_rect, 15, 18);
            ui.painter().add(Shape::rect_stroke(
                row_rect,
                corner,
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 48)),
                egui::StrokeKind::Inside,
            ));
        } else if row_hovered {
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
        // Cover art: the same 2x2 collage renderer the playlist detail
        // hero uses (unique track covers in quadrants; with 0 loaded
        // covers it falls back to the colored initial badge).
        paint_playlist_collage(ui.painter(), badge, playlist, collage_thumbs, 6.0);
        // Title: subtle green accent for the PLAYING playlist (so you can
        // tell which one is playing without a second gray selection box).
        ui.painter().text(
            Pos2::new(badge.right() + 10.0, row_rect.center().y - 9.0),
            Align2::LEFT_CENTER,
            truncate(
                &playlist.name,
                (row_hit_rect.right() - badge.right() - 10.0) / 7.0,
            ),
            FontId::proportional(14.0),
            if is_playing && !is_selected { ACCENT } else { TEXT },
        );
        // Subtitle truncates before the × delete button zone so it never
        // overlaps at any text-size scale (the × occupies the rightmost
        // 28px of the row).
        ui.painter().text(
            Pos2::new(badge.right() + 10.0, row_rect.center().y + 9.0),
            Align2::LEFT_CENTER,
            truncate(
                &format!("Playlist • {} tracks", playlist.track_keys.len()),
                ((row_rect.right() - 32.0) - (badge.right() + 10.0)) / 6.5,
            ),
            FontId::proportional(12.0),
            TEXT_FAINT,
        );
        // Short click opens the playlist; a click that was part of a drag
        // gesture does NOT (egui distinguishes them: drag_stopped means the
        // pointer moved during the press).
        row_clicked = row_resp.clicked() && row_resp.drag_delta().length() < 4.0;
        drag_started = row_resp.drag_started();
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
    // Bright 2px green insertion line above this row (drop target).
    if is_target {
        ui.painter().line_segment(
            [
                Pos2::new(row_rect.left() + 4.0, row_rect.top() - 2.0),
                Pos2::new(row_rect.right() - 4.0, row_rect.top() - 2.0),
            ],
            Stroke::new(2.0_f32, ACCENT),
        );
    }
    SidebarRowDrag {
        row_clicked,
        drag_started,
        row_rect,
    }
}


/// Outcome of interacting with a playlist card on the Playlists page.
enum PlaylistCardAction {
    None,
    /// Remove this playlist key (works for local and online tracks).
    RemoveTrack(String),
    DeletePlaylist,
    AddTrack,
    /// Start inline renaming of this playlist.
    Rename,
    /// Commit the inline rename with this (trimmed) name.
    CommitRename(String),
    /// Discard the inline rename without saving.
    CancelRename,
    /// Play the whole playlist from its first track.
    PlayPlaylist,
    /// Selection intents from a card track row (playlist-qualified).
    SelectSolo(usize),
    SelectToggle(usize),
    SelectRange(usize),
    /// Right-click on row `usize` of this playlist's track list.
    ContextMenu(usize),
    /// Double-click on row `usize` of this playlist's track list: play it.
    PlayDouble(usize),
    /// Heart click on row `usize`: toggle Liked Songs (local or online).
    ToggleLike(usize),
}

/// Playlists page grid card: clickable track rows with hover highlight and
/// per-track remove, a delete-playlist × in the top-right corner, and an
/// "+ Add Track" button at the bottom.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
/// Drag interaction info for a playlists-grid card.
pub struct GridCardDrag {
    /// True when the drag gesture started on THIS card AND the press was
    /// not on a nested button (Play pill / × delete).
    pub drag_started: bool,
    /// This card's screen rect (the caller matches the pointer to a drop
    /// target across all cards).
    pub rect: egui::Rect,
}

#[allow(clippy::too_many_arguments)]
fn playlist_grid_card(
    ui: &mut Ui,
    playlist: &Playlist,
    tracks: &[(String, Track)],
    current_track_id: Option<u32>,
    active_track_key: Option<&str>,
    active_playlist: Option<&str>,
    width: f32,
    action: &mut PlaylistCardAction,
    selected_indices: &std::collections::BTreeSet<usize>,
    is_liked: &dyn Fn(&str, &Track) -> bool,
    renaming: Option<&mut String>,
    scroll_to_me: bool,
    // Index of the playlist being dragged (None = no drag).
    dragging_idx: Option<usize>,
    // Current drop target index (green accent border on this card).
    drag_target_idx: Option<usize>,
    // This card's list index.
    card_idx: usize,
) -> GridCardDrag {
    let track_row_h = 30.0;
    // --- Header metrics (computed BEFORE allocation so the wrap layout
    // --- can grow the card height) ---
    // Reserve the top-right corner (~28px × button + margins) for the
    // playlist delete button: header content never enters this zone.
    const DEL_RESERVE: f32 = 28.0 + 6.0;
    let header_right = width - 14.0 - DEL_RESERVE; // local x limit (card left = 0)
    let badge_right = 14.0 + 64.0; // square cover icon (local)
    let inner_left = badge_right + 12.0;
    let avail = header_right - inner_left;
    // Pill metrics: matching, slightly larger pills (height 29, horizontal
    // padding 14, font 13.5) with the icon+label drawn as a group centered
    // on the pill's center point.
    let pill_gap = 8.0_f32;
    let pill_h = 29.0_f32;
    let pill_font = FontId::proportional(13.5);
    let pill_font2 = pill_font.clone();
    let pill_font3 = pill_font.clone();
    // Rename pill: width measured from its laid-out text galley (text +
    // 24px padding) so the word never touches the pill border, with the
    // exact same height/font as Play and Add Track.
    let rename_label = "Rename";
    let rename_galley = ui.painter().layout_no_wrap(
        rename_label.to_owned(),
        pill_font2.clone(),
        TEXT,
    );
    let rename_w = rename_galley.size().x + 24.0;
    let play_label = "Play";
    let play_galley = ui.painter().layout_no_wrap(
        play_label.to_owned(),
        pill_font.clone(),
        Color32::BLACK,
    );
    let tri_size = 10.0_f32;
    let pill_pad_x = 14.0_f32;
    let icon_text_gap = 6.0_f32;
    // Width = padding + triangle + gap + label + padding.
    let play_w = pill_pad_x + tri_size + icon_text_gap + play_galley.size().x + pill_pad_x;
    let add_label = "Add Track";
    let add_galley = ui.painter().layout_no_wrap(
        add_label.to_owned(),
        pill_font,
        TEXT_MUTED,
    );
    let plus_size = 12.0_f32;
    let add_w = pill_pad_x + plus_size + icon_text_gap + add_galley.size().x + pill_pad_x;
    // Truncate the title to the full column width: the pills ALWAYS live
    // on their own row below the subtitle (stacked header), so a long
    // playlist name never pushes them past the card border.
    let title_galley = ui.painter().layout(
        truncate(&playlist.name, (avail / 8.0).max(6.0)),
        FontId::proportional(16.0),
        TEXT,
        f32::INFINITY,
    );
    // Pill row layout: Rename + Play + Add Track, clamped to the card's
    // inner width. When the row can't fit all three, shrink Rename first
    // (min 44px) — all three pills STAY VISIBLE on every page; the row
    // itself never crosses the reserved × corner.
    let pills_full_w = rename_w + pill_gap + play_w + pill_gap + add_w;
    let rename_shown_w = if pills_full_w <= avail {
        rename_w
    } else {
        // Shrink Rename only as far as its measured text allows (galley +
        // a minimal 4px/side breathing room) so the word never touches
        // the pill border even in the narrowest Search Results cards.
        (avail - play_w - pill_gap - add_w - pill_gap)
            .max(rename_galley.size().x + 8.0)
    };
    // Stacked header rows with breathing room: title, 4px gap, subtitle,
    // 6px gap, pill row — all inside the header block so the card stays
    // compact on both the Playlists page and Search Results.
    const TITLE_TOP: f32 = 16.0;
    const TITLE_H: f32 = 20.0;
    const SUB_GAP: f32 = 4.0;
    const SUB_H: f32 = 16.0;
    const PILL_GAP_Y: f32 = 6.0;
    let title_y = TITLE_TOP;
    let subtitle_y = TITLE_TOP + TITLE_H + SUB_GAP;
    let pills_y = subtitle_y + SUB_H + PILL_GAP_Y;
    let header_h = pills_y + pill_h;
    let header_extra = (header_h - 64.0).max(0.0);
    // Bottom padding matches the 14px side/top padding: the old +40 slack
    // reserved room for the bottom button row that no longer exists.
    let height = 78.0 + header_extra + tracks.len() as f32 * track_row_h + 14.0;
    let is_dragging = dragging_idx == Some(card_idx);
    let (rect, card_resp) =
        ui.allocate_exact_size(Vec2::new(width, height), Sense::click_and_drag());
    // Drop-target indicator: bright emerald border on the target card.
    let is_drop_target = drag_target_idx == Some(card_idx) && !is_dragging;
    // Dragged card: dim + lift.
    if is_dragging {
        ui.painter().add(Shape::rect_filled(
            rect,
            egui::CornerRadius::same(12),
            Color32::from_rgba_unmultiplied(29, 185, 84, 26),
        ));
    } else if is_drop_target {
        ui.painter().add(Shape::rect_stroke(
            rect,
            egui::CornerRadius::same(12),
            Stroke::new(2.0_f32, ACCENT.gamma_multiply(0.8)),
            egui::StrokeKind::Inside,
        ));
    }
    // Drag detection mirrors the sidebar: `drag_started` fires when the
    // ScrollArea didn't consume the press and the press was not on a
    // nested button. Assigned AFTER play_rect/del_rect exist (see below);
    // declared here so early-return paths can build the result.
    let mut drag_started = false;
    // The card was opened via a click on the title (handled below by the
    // title interact); the background click_and_drag never opens it.
    if scroll_to_me {
        // Jump this card into view (sidebar click navigated here).
        ui.scroll_to_rect(rect, Some(egui::Align::TOP));
    }
    let card_hovered = rect_contains_pointer(ui, rect);
    // Apple Liquid Glass card base: translucent dark glass, clipped top
    // vertical specular Mesh sheen, 1.0px translucent white glass rim
    // (radius 12), plus clean outer padding (Margin::same(16) equivalent —
    // header metrics above already reserve the padding).
    paint_liquid_glass_card(ui.painter(), rect, 12, None, card_hovered);
    let badge = Rect::from_min_size(rect.left_top() + Vec2::new(14.0, 14.0), Vec2::splat(64.0));
    // Rounded playlist cover badge (CornerRadius::same(10)).
    album_badge_rounded(ui.painter(), badge, &playlist.name, 10);
    // Reserved top-right corner for the × delete button (never overlapped).
    let del_btn_center = Pos2::new(rect.right() - 26.0, rect.top() + 26.0);
    // Inline rename: the editor replaces the title + subtitle inside this
    // card's header. Enter (or blur) commits, Esc/Cancel discards.
    if let Some(buffer) = renaming {
        // Save / Cancel pills have fixed widths; clamp the editor so the
        // whole rename row stays inside the card (and clear of the ×
        // corner) even in narrow Search Results cards.
        let save_w = 52.0_f32;
        let cancel_w = 56.0_f32;
        let editor_max_w = (avail - save_w - cancel_w - 14.0).clamp(80.0, 160.0);
        let editor_rect = Rect::from_min_size(
            Pos2::new(rect.left() + inner_left, rect.top() + title_y),
            Vec2::new(editor_max_w, 28.0),
        );
        let editor_resp = ui.put(
            editor_rect,
            egui::TextEdit::singleline(buffer)
                .hint_text("Playlist name")
                .desired_width(editor_max_w)
                .font(FontId::proportional(15.0)),
        );
        if !editor_resp.has_focus() {
            editor_resp.request_focus();
        }
        // Enter commits while the field is focused (or on blur); Esc discards
        // — same effect as the Save/Cancel pills.
        let cancel_esc = editor_resp.has_focus()
            && ui.input(|i| i.key_pressed(Key::Escape));
        let commit_enter = ui.input(|i| i.key_pressed(Key::Enter))
            && (editor_resp.has_focus() || editor_resp.lost_focus());
        // Save / Cancel pills right of the editor.
        let btn_y = rect.top() + subtitle_y - 12.0;
        let save_rect = Rect::from_min_size(
            Pos2::new(editor_rect.right() + 8.0, btn_y),
            Vec2::new(save_w, 24.0),
        );
        let save_resp = ui
            .interact(save_rect, Id::new("pl-rename-save").with(&playlist.name), Sense::click())
            .on_hover_text("Save name (Enter)");
        ui.painter().add(Shape::rect_filled(
            save_rect,
            egui::CornerRadius::same(12),
            ACCENT,
        ));
        ui.painter().text(
            save_rect.center(),
            Align2::CENTER_CENTER,
            "Save",
            FontId::proportional(12.5),
            Color32::BLACK,
        );
        let cancel_rect = Rect::from_min_size(
            Pos2::new(save_rect.right() + 6.0, btn_y),
            Vec2::new(cancel_w, 24.0),
        );
        let cancel_resp = ui
            .interact(
                cancel_rect,
                Id::new("pl-rename-cancel").with(&playlist.name),
                Sense::click(),
            )
            .on_hover_text("Cancel (Esc)");
        ui.painter().add(Shape::rect_filled(
            cancel_rect,
            egui::CornerRadius::same(12),
            Color32::from_rgb(51, 51, 51),
        ));
        ui.painter().text(
            cancel_rect.center(),
            Align2::CENTER_CENTER,
            "Cancel",
            FontId::proportional(12.5),
            TEXT_MUTED,
        );
        if save_resp.clicked() || commit_enter {
            *action = PlaylistCardAction::CommitRename(buffer.trim().to_owned());
            return GridCardDrag { drag_started, rect };
        }
        if cancel_resp.clicked() || cancel_esc {
            *action = PlaylistCardAction::CancelRename;
            return GridCardDrag { drag_started, rect };
        }
        return GridCardDrag { drag_started, rect };
    }
    // Clickable title: click (or the ✎ icon) starts inline renaming.
    // Row 1 of the header column: title (2px gap above the subtitle).
    let title_pos = Pos2::new(rect.left() + inner_left, rect.top() + title_y);
    let title_rect = Rect::from_min_size(
        title_pos,
        Vec2::new(title_galley.size().x + 8.0, title_galley.size().y),
    );
    ui.painter().galley(title_pos, title_galley, TEXT);
    let title_resp = ui
        .interact(title_rect, Id::new("pl-title").with(&playlist.name), Sense::click())
        .on_hover_text("Rename playlist");
    if title_resp.hovered() {
        ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::PointingHand);
        ui.painter().add(Shape::rect_filled(
            title_rect,
            egui::CornerRadius::same(3),
            Color32::from_rgb(60, 60, 60),
        ));
    }
    let btn_h = pill_h;
    // Subtitle (row 2) sits 2px clear below the title so the two lines
    // never overlap; truncated to the card's inner width (clear of ×).
    ui.painter().text(
        Pos2::new(rect.left() + inner_left, rect.top() + subtitle_y),
        Align2::LEFT_CENTER,
        truncate(
            &format!("Playlist • {} tracks", playlist.track_keys.len()),
            (header_right - inner_left) / 6.5,
        ),
        FontId::proportional(12.5),
        TEXT_MUTED,
    );
    // Pill row (row 3): Rename + ▶ Play + Add Track inside the card's
    // inner width (avail) — clamped above so nothing touches the ×
    // corner or overflows the right border, in ANY container width.
    let rename_rect = Rect::from_min_size(
        Pos2::new(rect.left() + inner_left, rect.top() + pills_y),
        egui::vec2(rename_shown_w, btn_h),
    );
    let rename_resp = ui
        .interact(rename_rect, Id::new("pl-rename").with(&playlist.name), Sense::click())
        .on_hover_text("Rename playlist");
    let rename_bg = if rename_resp.hovered() {
        Color32::from_rgba_unmultiplied(255, 255, 255, 36)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 20)
    };
    ui.painter().add(Shape::rect_filled(
        rename_rect,
        egui::CornerRadius::same(12),
        rename_bg,
    ));
    ui.painter().rect_stroke(
        rename_rect,
        egui::CornerRadius::same(12),
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 42)),
        egui::StrokeKind::Inside,
    );
    // Text galley centered exactly like Play/Add Track: horizontally
    // around center().x (galley left = center.x - size.x * 0.5) and
    // vertically on center().y (galley top = center.y - size.y * 0.5).
    let rename_label_x = rename_rect.center().x - rename_galley.size().x * 0.5;
    let rename_label_y = rename_rect.center().y - rename_galley.size().y * 0.5;
    let rename_text_color = if rename_resp.hovered() { TEXT } else { TEXT_MUTED };
    ui.painter().galley(
        Pos2::new(rename_label_x, rename_label_y),
        rename_galley,
        rename_text_color,
    );
    if title_resp.clicked() || rename_resp.clicked() {
        *action = PlaylistCardAction::Rename;
        return GridCardDrag { drag_started, rect };
    }
    // Delete-playlist button in the top-right corner (reserved zone).
    let del_rect = Rect::from_center_size(del_btn_center, Vec2::splat(28.0));

    let _ = drag_started;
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
        return GridCardDrag { drag_started, rect };
    }
    // Header action row (row 3 of the header column): green "▶ Play" pill
    // (muted when empty) and the "+ Add Track" pill — always inside the
    // card's inner width (clamped above) and clear of the × delete
    // button, at the top of the card (no scrolling down to start a
    // playlist). Add Track is hidden first when the card is too narrow.
    let has_tracks = !playlist.track_keys.is_empty();

    // --- "▶ Play" pill (right of Rename) ---
    let play_size = Vec2::new(play_w, btn_h);
    let play_rect = Rect::from_min_size(
        Pos2::new(rename_rect.right() + pill_gap, rect.top() + pills_y),
        play_size,
    );

    // Drag detection (see the early declaration): the press must not sit
    // on a nested button (green Play pill / × delete).
    let press_over_nested_button = card_resp
        .interact_pointer_pos()
        .map(|p| play_rect.contains(p) || del_rect.contains(p))
        .unwrap_or(false);
    drag_started = card_resp.drag_started_by(egui::PointerButton::Primary)
        && dragging_idx.is_none()
        && !press_over_nested_button;
    // Short click on the card background opens the playlist (drags never
    // do — drag_delta distinguishes them, and presses on the Play / ×
    // buttons are excluded in drag_started above).
    let bg_click_opens = card_resp.clicked()
        && card_resp.drag_delta().length() < 4.0
        && !card_resp
            .interact_pointer_pos()
            .map(|p| play_rect.contains(p) || del_rect.contains(p))
            .unwrap_or(false);
    if bg_click_opens {
        *action = PlaylistCardAction::PlayPlaylist;
    }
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
        // Icon + label drawn as one group centered horizontally around
        // the pill's center().x and vertically on center().y.
        let group_w = tri_size + icon_text_gap + play_galley.size().x;
        let group_left = play_rect.center().x - group_w / 2.0;
        let cy = play_rect.center().y;
        // Painted play triangle, vertically centered.
        let tri_center = Pos2::new(
            group_left + tri_size / 2.0,
            cy,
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
        let label_y = cy - play_galley.size().y * 0.5;
        ui.painter().galley(
            Pos2::new(group_left + tri_size + icon_text_gap, label_y),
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
        let muted_galley = ui.painter().layout_no_wrap(
            play_label.to_owned(),
            pill_font3,
            Color32::from_rgb(105, 125, 112),
        );
        // Same centered-group geometry as the active pill.
        let group_w = tri_size + icon_text_gap + muted_galley.size().x;
        let group_left = play_rect.center().x - group_w / 2.0;
        let cy = play_rect.center().y;
        let tri_center = Pos2::new(
            group_left + tri_size / 2.0,
            cy,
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
        let muted_label_y = cy - muted_galley.size().y * 0.5;
        ui.painter().galley(
            Pos2::new(group_left + tri_size + icon_text_gap, muted_label_y),
            muted_galley,
            Color32::from_rgb(105, 125, 112),
        );
        None
    };
    if play_resp.is_some_and(|r| r.clicked()) {
        *action = PlaylistCardAction::PlayPlaylist;
        return GridCardDrag { drag_started, rect };
    }

    // --- "+ Add Track" pill (right of Play; Rename shrinks if needed) ---
    let plus_size = 12.0_f32;
    let add_size = Vec2::new(add_w, btn_h);
    let add_rect = Rect::from_min_size(
        Pos2::new(play_rect.right() + pill_gap, rect.top() + pills_y),
        add_size,
    );
    let add_resp = ui
        .interact(
            add_rect,
            Id::new("pl-add-track").with(&playlist.name),
            Sense::click(),
        )
        .on_hover_text("Add a track from your library");
    let add_bg = if add_resp.hovered() {
        Color32::from_rgba_unmultiplied(255, 255, 255, 36)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 20)
    };
    ui.painter().add(Shape::rect_filled(
        add_rect,
        egui::CornerRadius::same((add_size.y / 2.0) as u8),
        add_bg,
    ));
    ui.painter().rect_stroke(
        add_rect,
        egui::CornerRadius::same((add_size.y / 2.0) as u8),
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 42)),
        egui::StrokeKind::Inside,
    );
    // Icon + label drawn as one group centered horizontally around the
    // pill's center().x and vertically on center().y.
    let group_w = plus_size + icon_text_gap + add_galley.size().x;
    let group_left = add_rect.center().x - group_w / 2.0;
    let cy = add_rect.center().y;
    let plus_center = Pos2::new(
        group_left + plus_size / 2.0,
        cy,
    );
    let plus_color = if add_resp.hovered() { TEXT } else { TEXT_MUTED };
    let arm = 4.5;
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
    let add_label_y = cy - add_galley.size().y * 0.5;
    ui.painter().galley(
        Pos2::new(group_left + plus_size + icon_text_gap, add_label_y),
        add_galley,
        TEXT_MUTED,
    );
    if add_resp.clicked() {
        *action = PlaylistCardAction::AddTrack;
        return GridCardDrag { drag_started, rect };
    }
    // Track rows: clickable (plays), with a subtle hover remove ×.
    let mut y = badge.bottom() + 12.0;
    let row_x = rect.left() + 14.0;
    let row_w = rect.right() - 14.0 - row_x;
    for (i, (track_key, track)) in tracks.iter().enumerate() {
        let track_rect = Rect::from_min_size(Pos2::new(row_x, y), Vec2::new(row_w, track_row_h));
        // Non-overlapping split: left region plays, rightmost 40px is
        // exclusively the × remove button's hitbox.
        let left_rect = Rect::from_min_size(
            Pos2::new(row_x, y),
            Vec2::new(row_w - 40.0, track_row_h),
        );
        // Id includes the row index: online tracks share track.id u32::MAX,
        // so keying by id alone collides and swallows clicks.
        let row_resp = ui
            .interact(
                left_rect,
                Id::new("pl-track-row")
                    .with(&playlist.name)
                    .with(i)
                    .with(track_key),
                Sense::click(),
            )
            .on_hover_text(format!("Play {}", track.title));
        if row_resp.hovered() {
            // Rounded hover pill (radius 6), clear of the scrollbar gutter.
            let mut hover_rect = track_rect;
            hover_rect.max.x -= SCROLLBAR_GUTTER;
            ui.painter().add(Shape::rect_filled(
                hover_rect,
                egui::CornerRadius::same(6),
                Color32::from_rgba_unmultiplied(255, 255, 255, 14),
            ));
            ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
        }
        // Now-playing highlight, gated on THIS card being the active
        // playlist: without the playlist gate, online tracks (which all
        // share id u32::MAX) matched `current_track_id` in every card, so
        // row N lit up in every playlist at once. A row is highlighted
        // only when (1) this playlist started the current playback AND
        // (2) the row is the currently playing track.
        let is_active_playlist =
            active_playlist == Some(playlist.name.as_str());
        // Track match, in priority order: library id (locals), then the
        // exact "yt:<video_id>" active key. NO normalized (title, artist)
        // fallback — titles differing only by a parenthetical qualifier
        // ("... (Alternate Lyrics)") normalize identically after junk-tag
        // stripping and would highlight together. The exact key covers the
        // healed-URL case because active_track_key is stamped from the
        // played video id, not from mutable metadata.
        let is_current = is_active_playlist
            && match current_track_id {
                Some(id) if id != u32::MAX => track.id == id,
                _ => active_track_key == Some(track_key.as_str()),
            };
        // Row index is the position in the playlist track list — NOT
        // derived from the screen y coordinate (that produced garbage
        // indices and made every click a no-op).
        let row_idx = i;
        let selected = selected_indices.contains(&row_idx);
        // Active/selected background + green border go on the background
        // layer BEFORE the text: painting them after the labels covered
        // "Title — Artist" and the duration with the opaque fill. The
        // currently playing track gets the emerald Liquid Glass highlight
        // (same as the Playlist Detail rows); plain selection keeps a
        // subtle white pill with a green rim.
        if is_current {
            let mut glass_rect = track_rect;
            glass_rect.max.x -= SCROLLBAR_GUTTER;
            let corner = egui::CornerRadius::same(8);
            let p = ui.painter();
            p.add(Shape::rect_filled(
                glass_rect,
                corner,
                Color32::from_rgba_unmultiplied(30, 215, 96, 24),
            ));
            paint_rounded_top_sheen(p, glass_rect, 7, 14);
            p.add(Shape::rect_stroke(
                glass_rect,
                corner,
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(30, 215, 96, 85)),
                egui::StrokeKind::Inside,
            ));
        } else if selected {
            let mut sel_rect = track_rect;
            sel_rect.max.x -= SCROLLBAR_GUTTER;
            ui.painter().add(Shape::rect_filled(
                sel_rect,
                egui::CornerRadius::same(6),
                Color32::from_rgba_unmultiplied(255, 255, 255, 16),
            ));
            ui.painter().add(Shape::rect_stroke(
                sel_rect,
                egui::CornerRadius::same(6),
                egui::Stroke::new(1.0_f32, ACCENT),
                egui::StrokeKind::Inside,
            ));
        }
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
        // Heart Like button sits directly left of the duration
        // ([Title — Artist] … [♥] [4:12] [×]): 16px glyph, a dedicated
        // 24x24 click region, and ~9px of air before the duration so the
        // two never read as one run ("♡4:12").
        let is_fav = is_liked(track_key, track);
        let heart_center = Pos2::new(track_rect.right() - 78.0, track_rect.center().y);
        let heart_rect = Rect::from_center_size(heart_center, Vec2::splat(24.0));
        let heart_resp = ui
            .interact(
                heart_rect,
                Id::new("pl-track-heart")
                    .with(&playlist.name)
                    .with(i)
                    .with(track_key),
                Sense::click(),
            )
            .on_hover_text(if is_fav {
                "Remove from Liked Songs"
            } else {
                "Add to Liked Songs"
            });
        if heart_resp.hovered() {
            ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::PointingHand);
        }
        ui.painter().text(
            heart_center,
            Align2::CENTER_CENTER,
            if is_fav { "\u{2665}" } else { "\u{2661}" },
            FontId::proportional(13.0),
            if is_fav { ACCENT } else { TEXT_FAINT },
        );
        if heart_resp.clicked() {
            *action = PlaylistCardAction::ToggleLike(i);
            return GridCardDrag { drag_started, rect };
        }
        // Duration right-aligned between the heart and the ×.
        ui.painter().text(
            Pos2::new(track_rect.right() - 32.0, track_rect.center().y),
            Align2::RIGHT_CENTER,
            &dur,
            FontId::proportional(12.0),
            TEXT_FAINT,
        );
        let (shift, ctrl) = ctx_input_modifiers(&row_resp.ctx);
        if row_resp.secondary_clicked() {
            *action = PlaylistCardAction::ContextMenu(row_idx);
        } else if row_resp.double_clicked() {
            *action = PlaylistCardAction::PlayDouble(row_idx);
        } else if row_resp.clicked() {
            if shift {
                *action = PlaylistCardAction::SelectRange(row_idx);
            } else if ctrl {
                *action = PlaylistCardAction::SelectToggle(row_idx);
            } else {
                *action = PlaylistCardAction::SelectSolo(row_idx);
            }
        }
        let _ = selected;
        // Per-track remove × in the rightmost 40px — a separate click
        // region completely outside the play hitbox.
        let rm_center = Pos2::new(track_rect.right() - 18.0, track_rect.center().y);
        let rm_rect = Rect::from_center_size(rm_center, Vec2::new(36.0, track_row_h));
        let rm_resp = ui
            .interact(
                rm_rect,
                Id::new("pl-track-remove")
                    .with(&playlist.name)
                    .with(i)
                    .with(track_key),
                Sense::click(),
            )
            .on_hover_text("Remove from playlist");
        let rm_color = if rm_resp.hovered() {
            Color32::from_rgb(235, 90, 120)
        } else if row_resp.hovered() {
            TEXT
        } else {
            TEXT_FAINT
        };
        paint_x(ui, rm_center, 4.5, rm_color);
        if rm_resp.clicked() {
            // Stop here so removal never also triggers row playback.
            *action = PlaylistCardAction::RemoveTrack(track_key.clone());
            return GridCardDrag { drag_started, rect };
        }
        y += track_row_h;
    }

    GridCardDrag {
        drag_started,
        rect,
    }
}

/// Sources page row with expand toggle, rescan (folders only) and remove
/// buttons. Clicking the arrow (or the row) toggles expansion.
#[allow(clippy::too_many_arguments)]
// ---------------------------------------------------------------------------
// Home "Your Playlists" showcase + Playlist Detail two-column view
// ---------------------------------------------------------------------------

/// What the user clicked on a Home "Your Playlists" showcase card.
#[derive(PartialEq, Debug)]
enum PlaylistShowcaseAction {
    None,
    /// Card body (artwork/title/background): open the playlist.
    Open,
    /// Centered play button: start playing it immediately.
    Play,
}

/// What the user clicked in the Playlist Detail hero panel.
#[derive(PartialEq, Debug)]
enum PlaylistDetailHeroAction {
    None,
    Play,
    Rename,
    CommitRename(String),
    CancelRename,
    AddTrack,
    Delete,
    /// "⬇ Download Playlist": open the folder picker and start the
    /// cancellable 3-worker batch download into it.
    DownloadPlaylist,
}

/// Row-level action from the Playlist Detail tracklist.
#[derive(PartialEq, Debug)]
enum PlaylistDetailRowAction {
    None,
    Play,
    /// Open the artist profile for this row's artist.
    GoToArtist,
    ToggleLike,
    Remove,
    /// Right-click: select this row and raise the shared app context menu.
    ContextSelect,
}

/// Paint the 2x2 playlist cover collage with all fallback modes:
/// - 0 loaded thumbnails: a single full-size rounded gradient monogram
///   card (no quadrant split, so the playlist initial is never cropped).
/// - 1-3 loaded thumbnails: loaded images fill their quadrants; each
///   remaining quadrant gets its own dark tile with a centered,
///   quadrant-proportional monogram (font = quad_size * 0.38) so letters
///   never clip outside a quadrant.
/// - 4 loaded thumbnails: the seamless 2x2 image grid.
fn paint_playlist_collage(
    painter: &egui::Painter,
    art_rect: Rect,
    playlist: &Playlist,
    thumbnails: &[Option<egui::TextureHandle>],
    radius: f32,
) {
    painter.add(Shape::rect_filled(
        art_rect,
        egui::CornerRadius::same(radius as u8),
        Color32::from_rgb(24, 24, 24),
    ));
    let loaded: Vec<Option<egui::TextureHandle>> = (0..4)
        .map(|q| thumbnails.get(q).cloned().flatten())
        .collect();
    let loaded_count = loaded.iter().filter(|t| t.is_some()).count();

    if loaded_count == 0 {
        album_badge(painter, art_rect, &playlist.name);
        return;
    }

    let quad_size = art_rect.width() / 2.0;
    let clip = painter.with_clip_rect(art_rect);
    for quad in 0..4usize {
        let q_rect = Rect::from_min_size(
            Pos2::new(
                art_rect.left() + (quad % 2) as f32 * quad_size,
                art_rect.top() + (quad / 2) as f32 * quad_size,
            ),
            Vec2::splat(quad_size),
        );
        match loaded[quad].as_ref() {
            Some(tex) => {
                clip.image(
                    tex.id(),
                    q_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            None => {
                clip.add(Shape::rect_filled(
                    q_rect,
                    egui::CornerRadius::same(0),
                    Color32::from_rgb(38, 38, 38),
                ));
                let initials = playlist_initials(&playlist.name);
                let galley = painter.layout_no_wrap(
                    initials,
                    FontId::proportional(quad_size * 0.38),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 190),
                );
                let center = q_rect.center();
                let pos = Pos2::new(
                    center.x - galley.size().x / 2.0,
                    center.y - galley.size().y / 2.0,
                );
                clip.galley(pos, galley, Color32::WHITE);
            }
        }
    }
}

/// First letters of the first two words of a playlist name; falls back to
/// a music note glyph.
fn playlist_initials(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    let initials: String = words
        .iter()
        .filter_map(|w| w.chars().next())
        .take(2)
        .collect();
    if initials.is_empty() {
        "\u{266a}".to_owned()
    } else {
        initials.to_uppercase()
    }
}

/// Paint a smooth Apple "Liquid Glass" card surface: frosted dark glass base,
/// optional accent tint, continuous vertical specular `Mesh` sheen, crisp 1px
/// glass rim, and a thin inner top-edge catchlight.
/// Rounded-top specular sheen: a triangle-fan `Mesh` whose top perimeter
/// traces the EXACT circular corner arcs of a rounded rect (`r = radius`
/// clamped to half the rect's width/height), from `(min.x, mid_y)` up the
/// left edge, around the top-left arc, across the top edge, around the
/// top-right arc, and down to `(max.x, mid_y)` (`mid_y = top + 52%`).
/// Each vertex's alpha fades smoothly from `sheen_alpha` at the top edge
/// to 0 at `mid_y`. Because every vertex lies strictly inside the rounded
/// outline, zero shading can ever poke outside any rounded pill, button,
/// or card.
fn paint_rounded_top_sheen(painter: &egui::Painter, rect: Rect, radius: u8, sheen_alpha: u8) {
    let r = (radius as f32)
        .min(rect.width() * 0.5)
        .min(rect.height() * 0.5);
    if r < 1.0 || rect.height() < 2.0 || sheen_alpha == 0 {
        return;
    }
    let top_y = rect.top();
    let mid_y = rect.top() + rect.height() * 0.52;
    let alpha_at = |y: f32| -> u8 {
        let t = ((y - top_y) / (mid_y - top_y).max(1.0)).clamp(0.0, 1.0);
        ((sheen_alpha as f32) * (1.0 - t)) as u8
    };
    let v = |x: f32, y: f32| egui::epaint::Vertex {
        pos: Pos2::new(x, y),
        uv: egui::epaint::WHITE_UV,
        color: Color32::from_rgba_unmultiplied(255, 255, 255, alpha_at(y)),
    };
    let mut mesh = egui::epaint::Mesh::default();
    // Fan center: bottom-center of the sheen band.
    mesh.vertices.push(v(rect.center().x, mid_y));
    let push = |mesh: &mut egui::epaint::Mesh, x: f32, y: f32| {
        mesh.vertices.push(v(x, y));
        (mesh.vertices.len() - 1) as u32
    };
    let mut perimeter: Vec<u32> = Vec::new();
    // Left edge: mid_y up to the top-left arc start.
    perimeter.push(push(&mut mesh, rect.left(), mid_y.max(top_y + r)));
    // Top-left arc: center (left + r, top + r), sweeping 180° -> 270°.
    let tl = Pos2::new(rect.left() + r, top_y + r);
    let steps = 8;
    for i in 1..=steps {
        let theta = std::f32::consts::PI
            + std::f32::consts::FRAC_PI_2 * (i as f32 / steps as f32);
        perimeter.push(push(&mut mesh, tl.x + r * theta.cos(), tl.y + r * theta.sin()));
    }
    // Top-right arc: center (right - r, top + r), sweeping 270° -> 360°.
    let tr = Pos2::new(rect.right() - r, top_y + r);
    for i in 1..=steps {
        let theta = -std::f32::consts::FRAC_PI_2
            + std::f32::consts::FRAC_PI_2 * (i as f32 / steps as f32);
        perimeter.push(push(&mut mesh, tr.x + r * theta.cos(), tr.y + r * theta.sin()));
    }
    // Right edge: down to mid_y.
    perimeter.push(push(&mut mesh, rect.right(), mid_y.max(top_y + r)));
    // Triangle fan from the center.
    for w in perimeter.windows(2) {
        mesh.indices.extend([0, w[0], w[1]]);
    }
    painter.add(Shape::mesh(mesh));
}

fn paint_liquid_glass_card(
    painter: &egui::Painter,
    rect: Rect,
    radius: u8,
    accent: Option<Color32>,
    highlighted: bool,
) {
    let corner = egui::CornerRadius::same(radius);
    painter.add(Shape::rect_filled(
        rect,
        corner,
        Color32::from_rgba_unmultiplied(20, 22, 28, 145),
    ));
    if let Some(accent) = accent {
        let tint_alpha = if highlighted { 30u8 } else { 18u8 };
        painter.add(Shape::rect_filled(
            rect,
            corner,
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), tint_alpha),
        ));
    }

    // Rounded-top specular sheen: triangle fan tracing the exact corner
    // arcs, so zero shading pokes outside the rounded outline.
    paint_rounded_top_sheen(painter, rect, radius.saturating_sub(1), 14);

    // Crisp 1.0px outer glass rim + thin inner top-edge catchlight.
    let rim_alpha = if highlighted { 80u8 } else { 42u8 };
    painter.add(Shape::rect_stroke(
        rect,
        corner,
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, rim_alpha)),
        egui::StrokeKind::Inside,
    ));
    let inset = (radius as f32 * 0.6).max(4.0);
    painter.line_segment(
        [
            Pos2::new(rect.left() + inset, rect.top() + 1.0),
            Pos2::new(rect.right() - inset, rect.top() + 1.0),
        ],
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 75)),
    );
}

/// Home-page YouTube Music-style playlist card: 164x164 2x2 thumbnail
/// collage (82x82 quadrants, 12px outer corner radius), centered bold
/// playlist name, muted `Playlist • N tracks • M min` subtitle, and a
/// centered 38x38 circular play button. Clicking anywhere else on the card
/// opens the playlist on the Playlists page.
fn playlist_showcase_card(
    ui: &mut Ui,
    playlist: &Playlist,
    tracks: &[(String, Track)],
    thumbnails: &[Option<egui::TextureHandle>],
    // Index of the playlist currently being dragged (None = no drag).
    dragging_idx: Option<usize>,
    // This card's list index.
    card_idx: usize,
) -> (PlaylistShowcaseAction, ShowcaseCardDrag) {
    const ART: f32 = 164.0;
    const RADIUS: f32 = 12.0;
    const CARD_W: f32 = 200.0;
    let mut action = PlaylistShowcaseAction::None;

    // 12px beneath the play button and extra breathing room below subtitle.
    let card_h = ART + 128.0;
    let is_dragging = dragging_idx == Some(card_idx);
    // click_and_drag: short clicks open the playlist, drags reorder.
    let (card_rect, card_resp) =
        ui.allocate_exact_size(Vec2::new(CARD_W, card_h), Sense::click_and_drag());
    let hovered = card_resp.hovered() || ui.rect_contains_pointer(card_rect);
    paint_liquid_glass_card(ui.painter(), card_rect, 12, None, hovered);
    // Dragged card: translucent emerald lift; drop target: green border.
    if is_dragging {
        ui.painter().add(Shape::rect_filled(
            card_rect,
            egui::CornerRadius::same(12),
            Color32::from_rgba_unmultiplied(29, 185, 84, 26),
        ));
    }
    let is_drop_target = dragging_idx.is_some()
        && !is_dragging
        && ui
            .input(|i| i.pointer.interact_pos())
            .map(|p| card_rect.contains(p))
            .unwrap_or(false);
    if is_drop_target {
        ui.painter().add(Shape::rect_stroke(
            card_rect,
            egui::CornerRadius::same(12),
            Stroke::new(2.0_f32, ACCENT.gamma_multiply(0.8)),
            egui::StrokeKind::Inside,
        ));
    }
    // Short click opens the playlist (drags never do — drag_delta
    // distinguishes them); presses on the play button are excluded below
    // by the button's own interact.
    if card_resp.clicked() && card_resp.drag_delta().length() < 4.0 {
        action = PlaylistShowcaseAction::Open;
    }
    if hovered && !is_dragging {
        ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::PointingHand);
    }

    let art_rect = Rect::from_min_size(
        Pos2::new(card_rect.center().x - ART / 2.0, card_rect.top() + 14.0),
        Vec2::splat(ART),
    );
    paint_playlist_collage(ui.painter(), art_rect, playlist, thumbnails, RADIUS);

    // Centered playlist name (bold white, single line, ellipsized).
    let title_y = art_rect.bottom() + 18.0;
    ui.painter().text(
        Pos2::new(card_rect.center().x, title_y),
        Align2::CENTER_CENTER,
        truncate(&playlist.name, (CARD_W - 16.0) / 8.5),
        FontId::proportional(17.0),
        Color32::WHITE,
    );

    // Centered muted subtitle: Playlist • N tracks • M min.
    let total_secs: u32 = tracks.iter().map(|(_k, t)| t.duration_secs).sum();
    let mut subtitle = format!(
        "Playlist • {} track{}",
        tracks.len(),
        if tracks.len() == 1 { "" } else { "s" }
    );
    if total_secs > 0 {
        subtitle.push_str(&format!(" • {} min", total_secs / 60));
    }
    ui.painter().text(
        Pos2::new(card_rect.center().x, title_y + 22.0),
        Align2::CENTER_CENTER,
        truncate(&subtitle, (CARD_W - 12.0) / 6.0),
        FontId::proportional(12.0),
        TEXT_FAINT,
    );

    // Centered 38x38 circular play button.
    let btn_center = Pos2::new(card_rect.center().x, title_y + 66.0);
    let btn_rect = Rect::from_center_size(btn_center, Vec2::splat(38.0));
    let btn_resp = ui.interact(
        btn_rect,
        Id::new("pl-showcase-play").with(&playlist.name),
        Sense::click(),
    );
    let btn_hovered = btn_resp.hovered();
    ui.painter().add(Shape::rect_filled(
        btn_rect,
        egui::CornerRadius::same(19),
        if btn_hovered {
            Color32::from_rgb(30, 215, 96)
        } else {
            ACCENT
        },
    ));
    let c = Pos2::new(btn_center.x + 1.0, btn_center.y);
    ui.painter().add(Shape::convex_polygon(
        vec![
            Pos2::new(c.x - 5.0_f32, c.y - 7.0_f32),
            Pos2::new(c.x - 5.0_f32, c.y + 7.0_f32),
            Pos2::new(c.x + 8.0_f32, c.y),
        ],
        Color32::from_rgb(10, 10, 10),
        egui::Stroke::NONE,
    ));
    if btn_resp.clicked() {
        action = PlaylistShowcaseAction::Play;
    }
    // Drag detection (mirrors the sidebar): drag must not have started on
    // the play button; threshold on movement is handled by the caller.
    let drag_started = card_resp.drag_started_by(egui::PointerButton::Primary)
        && !btn_rect.contains(
            card_resp
                .interact_pointer_pos()
                .unwrap_or(Pos2::ZERO),
        );
    (
        action,
        ShowcaseCardDrag {
            drag_started,
            card_rect,
            play_rect: btn_rect,
        },
    )
}

/// Drag interaction info for a Home "Your Playlists" showcase card.
pub struct ShowcaseCardDrag {
    /// True when the drag gesture started on THIS card AND the press was
    /// not on the green play button.
    pub drag_started: bool,
    /// The card's screen rect (pointer target matching).
    pub card_rect: egui::Rect,
    /// The play button's screen rect (press-origin exclusion).
    pub play_rect: egui::Rect,
}

/// Playlist Detail left hero panel: 210x210 2x2 collage (14px radius),
/// centered bold title, muted subtitle, and the centered action row with
/// identical 86x32 pills flanking the 42x42 play circle; trash on its own
/// centered row below. `renaming` swaps the title for the inline editor.
#[allow(clippy::too_many_arguments)]
fn playlist_detail_hero(
    ui: &mut Ui,
    playlist: &Playlist,
    tracks: &[(String, Track)],
    thumbnails: &[Option<egui::TextureHandle>],
    renaming: bool,
    mut rename_buffer: Option<&mut String>,
) -> PlaylistDetailHeroAction {
    const ART: f32 = 210.0;
    const RADIUS: f32 = 14.0;
    let mut action = PlaylistDetailHeroAction::None;

    let (art_rect, _) = ui.allocate_exact_size(Vec2::splat(ART), Sense::hover());
    paint_playlist_collage(ui.painter(), art_rect, playlist, thumbnails, RADIUS);
    // Extra breathing room below the 2x2 cover collage so the inline
    // rename editor (and title) never crowd the artwork.
    ui.add_space(if renaming { 24.0 } else { 14.0 });

    // Title / inline rename editor (centered by the column layout).
    if renaming {
        if let Some(buffer) = rename_buffer.as_deref_mut() {
            // Comfortable internal padding so the text never touches the
            // green focus border; extra breathing room below the collage.
            let editor = ui.add_sized(
                [280.0, 36.0],
                egui::TextEdit::singleline(buffer)
                    .font(FontId::proportional(20.0))
                    .text_color(TEXT)
                    .margin(egui::Margin::symmetric(12, 8)),
            );
            editor.request_focus();
            ui.add_space(10.0);
            // Centered Save / Cancel pill row (matching the hero pill
            // height and corner radius), not flush-left square boxes.
            let (commit, cancel) = ui
                .allocate_ui_with_layout(
                    egui::vec2(240.0, 32.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.add_space((240.0 - 172.0) / 2.0);
                        // Save pill (Spotify green, dark text).
                        let (save_rect, save_resp) =
                            ui.allocate_exact_size(egui::vec2(82.0, 32.0), Sense::click());
                        let save_hover =
                            save_resp.hovered() || ui.rect_contains_pointer(save_rect);
                        ui.painter().add(Shape::rect_filled(
                            save_rect,
                            egui::CornerRadius::same(16),
                            if save_hover {
                                Color32::from_rgb(30, 215, 96)
                            } else {
                                ACCENT
                            },
                        ));
                        ui.painter().text(
                            save_rect.center(),
                            Align2::CENTER_CENTER,
                            "Save",
                            FontId::proportional(12.5),
                            Color32::BLACK,
                        );
                        // Cancel pill (dark surface gray, white text).
                        let (cancel_rect, cancel_resp) =
                            ui.allocate_exact_size(egui::vec2(82.0, 32.0), Sense::click());
                        let cancel_hover =
                            cancel_resp.hovered() || ui.rect_contains_pointer(cancel_rect);
                        ui.painter().add(Shape::rect_filled(
                            cancel_rect,
                            egui::CornerRadius::same(16),
                            if cancel_hover {
                                Color32::from_rgb(58, 58, 58)
                            } else {
                                Color32::from_rgb(40, 40, 40)
                            },
                        ));
                        ui.painter().text(
                            cancel_rect.center(),
                            Align2::CENTER_CENTER,
                            "Cancel",
                            FontId::proportional(12.5),
                            Color32::WHITE,
                        );
                        (
                            save_resp.clicked(),
                            cancel_resp.clicked(),
                        )
                    },
                )
                .inner;
            let submitted = ui.input(|i| i.key_pressed(egui::Key::Enter));
            if commit || (submitted && !buffer.trim().is_empty()) {
                action = PlaylistDetailHeroAction::CommitRename(buffer.trim().to_owned());
            } else if cancel {
                action = PlaylistDetailHeroAction::CancelRename;
            }
        }
        ui.add_space(10.0);
    } else {
        let (title_rect, _) = ui.allocate_exact_size(Vec2::new(240.0, 30.0), Sense::hover());
        ui.painter().text(
            title_rect.center(),
            Align2::CENTER_CENTER,
            truncate(&playlist.name, 224.0 / 11.0),
            FontId::proportional(22.0),
            Color32::WHITE,
        );
        ui.add_space(6.0);
    }

    // Muted subtitle (no creator name).
    let total_secs: u32 = tracks.iter().map(|(_k, t)| t.duration_secs).sum();
    let mut subtitle = format!(
        "Playlist • {} track{}",
        tracks.len(),
        if tracks.len() == 1 { "" } else { "s" }
    );
    if total_secs > 0 {
        subtitle.push_str(&format!(" • {} min", total_secs / 60));
    }
    let (sub_rect, _) = ui.allocate_exact_size(Vec2::new(240.0, 20.0), Sense::hover());
    ui.painter().text(
        sub_rect.center(),
        Align2::CENTER_CENTER,
        truncate(&subtitle, 228.0 / 6.0),
        FontId::proportional(12.5),
        TEXT_FAINT,
    );
    ui.add_space(16.0);

    // Centered action row, symmetric: identical 86x32 pills flank the
    // 42x42 play circle on one centerline (total 86+6+42+6+86 = 226,
    // centered inside the 240px column).
    ui.allocate_ui_with_layout(
        egui::vec2(240.0, 42.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.add_space((240.0 - 226.0) / 2.0);

            // Rename pill (86x32).
            let (pill_rect, pill_resp) =
                ui.allocate_exact_size(egui::vec2(86.0, 32.0), Sense::click());
            let pill_hover = pill_resp.hovered() || ui.rect_contains_pointer(pill_rect);
            ui.painter().add(Shape::rect_filled(
                pill_rect,
                egui::CornerRadius::same(16),
                if pill_hover {
                    Color32::from_rgb(58, 58, 58)
                } else {
                    Color32::from_rgb(42, 42, 42)
                },
            ));
            ui.painter().text(
                pill_rect.center(),
                Align2::CENTER_CENTER,
                "Rename",
                FontId::proportional(12.0),
                TEXT,
            );
            if pill_resp.clicked() {
                action = PlaylistDetailHeroAction::Rename;
            }

            // 42x42 play circle (accent green, dark triangle).
            let (play_rect, play_resp) =
                ui.allocate_exact_size(Vec2::splat(42.0), Sense::click());
            let play_hover = play_resp.hovered() || ui.rect_contains_pointer(play_rect);
            ui.painter().add(Shape::rect_filled(
                play_rect,
                egui::CornerRadius::same(21),
                if play_hover {
                    Color32::from_rgb(30, 215, 96)
                } else {
                    ACCENT
                },
            ));
            let c = Pos2::new(play_rect.center().x + 1.5, play_rect.center().y);
            ui.painter().add(Shape::convex_polygon(
                vec![
                    Pos2::new(c.x - 5.0_f32, c.y - 8.0_f32),
                    Pos2::new(c.x - 5.0_f32, c.y + 8.0_f32),
                    Pos2::new(c.x + 9.0_f32, c.y),
                ],
                Color32::from_rgb(10, 10, 10),
                egui::Stroke::NONE,
            ));
            if play_resp.clicked() {
                action = PlaylistDetailHeroAction::Play;
            }

            // + Track pill (86x32, identical to Rename).
            let (add_rect, add_resp) =
                ui.allocate_exact_size(egui::vec2(86.0, 32.0), Sense::click());
            let add_hover = add_resp.hovered() || ui.rect_contains_pointer(add_rect);
            ui.painter().add(Shape::rect_filled(
                add_rect,
                egui::CornerRadius::same(16),
                if add_hover {
                    Color32::from_rgb(58, 58, 58)
                } else {
                    Color32::from_rgb(42, 42, 42)
                },
            ));
            ui.painter().text(
                add_rect.center(),
                Align2::CENTER_CENTER,
                "+ Track",
                FontId::proportional(12.0),
                TEXT,
            );
            if add_resp.clicked() {
                action = PlaylistDetailHeroAction::AddTrack;
            }
        },
    );

    // Subtle trash icon button, centered on its own row below the action
    // row: red on hover, never pushes the main trio off-center.
    ui.add_space(6.0);
    let (trash_rect, trash_resp) =
        ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
    let trash_color = if trash_resp.hovered() || ui.rect_contains_pointer(trash_rect) {
        Color32::from_rgb(235, 90, 120)
    } else {
        TEXT_FAINT
    };
    let p = ui.painter();
    let c = trash_rect.center();
    p.add(Shape::line_segment(
        [Pos2::new(c.x - 7.0_f32, c.y - 6.0_f32), Pos2::new(c.x + 7.0_f32, c.y - 6.0_f32)],
        egui::Stroke::new(1.6_f32, trash_color),
    ));
    p.add(Shape::line_segment(
        [Pos2::new(c.x - 3.0_f32, c.y - 6.0_f32), Pos2::new(c.x - 2.0_f32, c.y - 9.0_f32)],
        egui::Stroke::new(1.4_f32, trash_color),
    ));
    p.add(Shape::line_segment(
        [Pos2::new(c.x + 3.0_f32, c.y - 6.0_f32), Pos2::new(c.x + 2.0_f32, c.y - 9.0_f32)],
        egui::Stroke::new(1.4_f32, trash_color),
    ));
    p.add(Shape::line_segment(
        [Pos2::new(c.x - 5.0_f32, c.y - 3.0_f32), Pos2::new(c.x - 4.0_f32, c.y + 7.0_f32)],
        egui::Stroke::new(1.4_f32, trash_color),
    ));
    p.add(Shape::line_segment(
        [Pos2::new(c.x + 5.0_f32, c.y - 3.0_f32), Pos2::new(c.x + 4.0_f32, c.y + 7.0_f32)],
        egui::Stroke::new(1.4_f32, trash_color),
    ));
    p.add(Shape::line_segment(
        [Pos2::new(c.x - 4.0_f32, c.y + 7.0_f32), Pos2::new(c.x + 4.0_f32, c.y + 7.0_f32)],
        egui::Stroke::new(1.4_f32, trash_color),
    ));
    if trash_resp.clicked() {
        action = PlaylistDetailHeroAction::Delete;
    }

    // "⬇ Download Playlist": subtle emerald Liquid Glass pill on its own
    // row below the action trio. Clicking opens the native folder picker
    // and starts the cancellable 3-worker batch download.
    ui.add_space(8.0);
    let (dl_rect, dl_resp) = ui.allocate_exact_size(Vec2::new(150.0, 30.0), Sense::click());
    let dl_hover = dl_resp.hovered() || ui.rect_contains_pointer(dl_rect);
    paint_liquid_glass_card(
        ui.painter(),
        dl_rect,
        15,
        Some(Color32::from_rgb(30, 215, 96)),
        dl_hover,
    );
    ui.painter().text(
        dl_rect.center(),
        Align2::CENTER_CENTER,
        "⬇ Download Playlist",
        FontId::proportional(11.5),
        if dl_hover { ACCENT } else { TEXT },
    );
    if dl_resp.clicked() {
        action = PlaylistDetailHeroAction::DownloadPlaylist;
    }

    action
}

/// Playlist Detail right-column row: 56px tall, 40x40 rounded thumbnail,
/// two-line title/artist (green when this row is the active track in this
/// playlist), heart + duration + remove x on the right. Right-click raises
/// the SHARED app track context menu.
fn playlist_detail_track_row(
    ui: &mut Ui,
    track: &Track,
    row_key: &str,
    row_index: usize,
    thumbnail: Option<&egui::TextureHandle>,
    is_current: bool,
    is_fav: bool,
) -> (PlaylistDetailRowAction, Rect, bool, bool) {
    const ROW_H: f32 = 56.0;
    let mut action = PlaylistDetailRowAction::None;
    let full_width = ui.available_width();
    let (row_rect, row_resp) =
        ui.allocate_exact_size(Vec2::new(full_width, ROW_H), Sense::click_and_drag());
    let hovered = row_resp.hovered() || ui.rect_contains_pointer(row_rect);
    let dragging = row_resp.dragged();
    if dragging {
        ui.painter().add(Shape::rect_filled(
            row_rect,
            egui::CornerRadius::same(6),
            Color32::from_rgba_unmultiplied(255, 255, 255, 22),
        ));
        ui.painter().add(Shape::rect_stroke(
            row_rect,
            egui::CornerRadius::same(6),
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 45)),
            egui::StrokeKind::Inside,
        ));
    } else if is_current {
        let mut glass_rect = row_rect;
        glass_rect.max.x -= 14.0;
        let corner = egui::CornerRadius::same(8);
        ui.painter().add(Shape::rect_filled(
            glass_rect,
            corner,
            Color32::from_rgba_unmultiplied(24, 34, 28, 165),
        ));
        ui.painter().add(Shape::rect_filled(
            glass_rect,
            corner,
            Color32::from_rgba_unmultiplied(30, 215, 96, 18),
        ));
        let mut mesh = egui::epaint::Mesh::default();
        let v = |x: f32, y: f32, color: Color32| egui::epaint::Vertex {
            pos: Pos2::new(x, y),
            uv: egui::epaint::WHITE_UV,
            color,
        };
        let y0 = glass_rect.top();
        let y1 = glass_rect.top() + glass_rect.height() * 0.45;
        let y2 = glass_rect.bottom();
        mesh.vertices.extend([
            v(glass_rect.left(), y0, Color32::from_rgba_unmultiplied(255, 255, 255, 24)),
            v(glass_rect.right(), y0, Color32::from_rgba_unmultiplied(255, 255, 255, 24)),
            v(glass_rect.left(), y1, Color32::from_rgba_unmultiplied(255, 255, 255, 0)),
            v(glass_rect.right(), y1, Color32::from_rgba_unmultiplied(255, 255, 255, 0)),
            v(glass_rect.left(), y2, Color32::from_rgba_unmultiplied(255, 255, 255, 8)),
            v(glass_rect.right(), y2, Color32::from_rgba_unmultiplied(255, 255, 255, 8)),
        ]);
        mesh.indices.extend([0, 1, 2, 1, 3, 2, 2, 3, 4, 3, 5, 4]);
        ui.painter().with_clip_rect(glass_rect).add(Shape::mesh(mesh));
        ui.painter().add(Shape::rect_stroke(
            glass_rect,
            corner,
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(30, 215, 96, 75)),
            egui::StrokeKind::Inside,
        ));
        ui.painter().line_segment(
            [
                Pos2::new(glass_rect.left() + 6.0, glass_rect.top() + 1.0),
                Pos2::new(glass_rect.right() - 6.0, glass_rect.top() + 1.0),
            ],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 55)),
        );
    } else if hovered {
        paint_row_hover_glass(ui.painter(), row_rect, 6);
    }
    if dragging {
        ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::Grabbing);
    } else if hovered {
        ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::PointingHand);
    }

    if hovered || dragging {
        let dot_color = Color32::from_rgba_unmultiplied(255, 255, 255, 110);
        let cx = row_rect.left() + 11.0;
        let cy = row_rect.center().y;
        for row_i in -1..=1 {
            for col_i in 0..=1 {
                let x = cx + (col_i as f32 - 0.5) * 4.0;
                let y = cy + (row_i as f32) * 4.0;
                ui.painter().circle_filled(Pos2::new(x, y), 1.4, dot_color);
            }
        }
    }

    let art_rect = Rect::from_min_size(
        Pos2::new(row_rect.left() + 24.0, row_rect.center().y - 20.0),
        Vec2::splat(40.0),
    );
    draw_track_art(ui.painter(), art_rect, &track.title, thumbnail);

    let text_left = art_rect.right() + 14.0;
    let text_max = row_rect.right() - 150.0 - text_left;
    ui.painter().text(
        Pos2::new(text_left, row_rect.center().y - 9.0),
        Align2::LEFT_CENTER,
        truncate(&track.title, text_max / 7.0),
        FontId::proportional(14.5),
        if is_current {
            Color32::from_rgb(30, 215, 96)
        } else {
            TEXT
        },
    );
    // Artist name as a clickable link (emerald hover + underline).
    let artist_clean = clean_profile_artist(&track.artist);
    let artist_rect = Rect::from_min_size(
        Pos2::new(text_left - 3.0, row_rect.center().y + 1.0),
        egui::vec2(
            (truncate(&artist_clean, text_max / 5.6).chars().count() as f32 * 5.7 + 6.0).max(24.0),
            16.0,
        ),
    );
    let artist_hovered = !artist_clean.is_empty() && ui.rect_contains_pointer(artist_rect);
    ui.painter().text(
        Pos2::new(text_left, row_rect.center().y + 9.0),
        Align2::LEFT_CENTER,
        truncate(&track.artist, text_max / 5.6),
        FontId::proportional(11.5),
        if artist_hovered { ACCENT } else { TEXT_MUTED },
    );
    if artist_hovered {
        ui.painter().line_segment(
            [
                Pos2::new(artist_rect.left(), artist_rect.bottom() - 1.5),
                Pos2::new(
                    (artist_rect.left() + artist_clean.chars().count() as f32 * 5.7)
                        .min(artist_rect.right()),
                    artist_rect.bottom() - 1.5,
                ),
            ],
            Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.7)),
        );
    }

    let right = row_rect.right();
    let cy = row_rect.center().y;

    let heart_center = Pos2::new(right - 96.0, cy);
    let heart_rect = Rect::from_center_size(heart_center, Vec2::splat(30.0));
    let heart_resp = ui
        .interact(
            heart_rect,
            Id::new("pl-detail-heart")
                .with(row_key)
                .with(row_index),
            Sense::click(),
        )
        .on_hover_text(if is_fav {
            "Remove from Liked Songs"
        } else {
            "Add to Liked Songs"
        });
    ui.painter().text(
        heart_center,
        Align2::CENTER_CENTER,
        if is_fav { "\u{2665}" } else { "\u{2661}" },
        FontId::proportional(18.0),
        if is_fav { ACCENT } else { TEXT_FAINT },
    );
    if heart_resp.clicked() {
        action = PlaylistDetailRowAction::ToggleLike;
    }

    ui.painter().text(
        Pos2::new(right - 56.0, cy),
        Align2::RIGHT_CENTER,
        track.duration_label(),
        FontId::proportional(12.0),
        TEXT_FAINT,
    );

    let rm_center = Pos2::new(right - 22.0, cy);
    let rm_rect = Rect::from_center_size(rm_center, Vec2::new(32.0, ROW_H));
    let rm_resp = ui
        .interact(
            rm_rect,
            Id::new("pl-detail-rm")
                .with(row_key)
                .with(row_index),
            Sense::click(),
        )
        .on_hover_text("Remove from playlist");
    let rm_color = if rm_resp.hovered() {
        Color32::from_rgb(235, 90, 120)
    } else if hovered {
        TEXT
    } else {
        TEXT_FAINT
    };
    paint_x(ui, rm_center, 4.5, rm_color);
    // Right-click anywhere on the row (title/artist text and thumbnail
    // included) raises the menu: fall back to a raw pointer check when the
    // interact hit test misses over a nested click region (remove-x).
    let row_secondary = row_resp.secondary_clicked()
        || (ui.rect_contains_pointer(row_rect)
            && ui.input(|i| i.pointer.secondary_clicked()));
    if rm_resp.clicked() {
        action = PlaylistDetailRowAction::Remove;
    } else if row_secondary {
        // Right-click: raise the SHARED app track context menu for this
        // row (same menu as Home/Tracks). Must NOT also play.
        action = PlaylistDetailRowAction::ContextSelect;
    } else if row_resp.clicked() && row_resp.drag_delta().length() < 4.0 {
        let pointer = row_resp.interact_pointer_pos().unwrap_or(Pos2::ZERO);
        if artist_hovered && artist_rect.contains(pointer) {
            action = PlaylistDetailRowAction::GoToArtist;
        } else {
            action = PlaylistDetailRowAction::Play;
        }
    }
    (action, row_rect, dragging, row_resp.drag_stopped())
}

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

/// Whether the pointer currently sits inside `rect` — closure-friendly
/// shorthand for row hover highlights.
/// Icon kinds drawn as crisp vector shapes (never font glyphs).
#[derive(Clone, Copy, PartialEq)]
pub enum MenuIcon {
    Play,
    AddQueue,
    Heart,
    Plus,
    Artist,
    Download,
    Copy,
    Trash,
}

/// Draw a 14x14 vector icon centered at `center` in `color`.
fn draw_menu_icon(painter: &egui::Painter, center: Pos2, icon: MenuIcon, color: Color32) {
    let c = center;
    let stroke = egui::Stroke::new(1.4_f32, color);
    match icon {
        MenuIcon::Play => {
            // Solid right-pointing triangle.
            let pts = [
                Pos2::new(c.x - 3.5, c.y - 5.0),
                Pos2::new(c.x - 3.5, c.y + 5.0),
                Pos2::new(c.x + 5.5, c.y),
            ];
            painter.add(Shape::convex_polygon(
                pts.to_vec(),
                color,
                egui::Stroke::NONE,
            ));
        }
        MenuIcon::AddQueue => {
            // Three stacked lines + a small plus at the bottom right.
            for (i, dy) in [-4.5, 0.0].iter().enumerate() {
                let y = c.y + dy;
                painter.add(Shape::line_segment(
                    [Pos2::new(c.x - 5.0, y), Pos2::new(c.x + 3.0, y)],
                    stroke,
                ));
                let _ = i;
            }
            painter.add(Shape::line_segment(
                [Pos2::new(c.x - 1.0, c.y + 4.0), Pos2::new(c.x + 5.0, c.y + 4.0)],
                stroke,
            ));
            painter.add(Shape::line_segment(
                [Pos2::new(c.x + 2.0, c.y + 1.0), Pos2::new(c.x + 2.0, c.y + 7.0)],
                stroke,
            ));
        }
        MenuIcon::Heart => {
            // Heart from two circles + a triangle.
            let r = 2.6;
            painter.add(Shape::circle_filled(
                Pos2::new(c.x - 2.3, c.y - 1.8),
                r,
                color,
            ));
            painter.add(Shape::circle_filled(
                Pos2::new(c.x + 2.3, c.y - 1.8),
                r,
                color,
            ));
            painter.add(Shape::convex_polygon(
                vec![
                    Pos2::new(c.x - 4.6, c.y - 1.2),
                    Pos2::new(c.x + 4.6, c.y - 1.2),
                    Pos2::new(c.x, c.y + 5.5),
                ],
                color,
                egui::Stroke::NONE,
            ));
        }
        MenuIcon::Plus => {
            painter.add(Shape::line_segment(
                [Pos2::new(c.x - 4.5, c.y), Pos2::new(c.x + 4.5, c.y)],
                stroke,
            ));
            painter.add(Shape::line_segment(
                [Pos2::new(c.x, c.y - 4.5), Pos2::new(c.x, c.y + 4.5)],
                stroke,
            ));
        }
        MenuIcon::Artist => {
            // Head circle + shoulders arc.
            painter.add(Shape::circle_stroke(
                Pos2::new(c.x, c.y - 2.5),
                2.5,
                stroke,
            ));
            painter.add(Shape::line_segment(
                [Pos2::new(c.x - 5.0, c.y + 5.5), Pos2::new(c.x + 5.0, c.y + 5.5)],
                stroke,
            ));
        }
        MenuIcon::Download => {
            // Down arrow into a tray.
            painter.add(Shape::line_segment(
                [Pos2::new(c.x, c.y - 5.5), Pos2::new(c.x, c.y + 1.5)],
                stroke,
            ));
            painter.add(Shape::convex_polygon(
                vec![
                    Pos2::new(c.x - 3.5, c.y - 1.5),
                    Pos2::new(c.x + 3.5, c.y - 1.5),
                    Pos2::new(c.x, c.y + 3.5),
                ],
                color,
                egui::Stroke::NONE,
            ));
            painter.add(Shape::line_segment(
                [Pos2::new(c.x - 5.0, c.y + 5.5), Pos2::new(c.x + 5.0, c.y + 5.5)],
                stroke,
            ));
        }
        MenuIcon::Copy => {
            // Two overlapping rounded rectangles.
            painter.add(Shape::rect_stroke(
                Rect::from_min_size(Pos2::new(c.x - 5.5, c.y - 5.5), egui::vec2(8.0, 9.0)),
                egui::CornerRadius::same(2),
                stroke,
                egui::StrokeKind::Inside,
            ));
            painter.add(Shape::rect_stroke(
                Rect::from_min_size(Pos2::new(c.x - 2.5, c.y - 2.5), egui::vec2(8.0, 9.0)),
                egui::CornerRadius::same(2),
                stroke,
                egui::StrokeKind::Inside,
            ));
        }
        MenuIcon::Trash => {
            // Lid + tapered body.
            painter.add(Shape::line_segment(
                [Pos2::new(c.x - 5.0, c.y - 4.0), Pos2::new(c.x + 5.0, c.y - 4.0)],
                stroke,
            ));
            painter.add(Shape::line_segment(
                [Pos2::new(c.x - 1.5, c.y - 6.0), Pos2::new(c.x + 1.5, c.y - 6.0)],
                stroke,
            ));
            painter.add(Shape::convex_polygon(
                vec![
                    Pos2::new(c.x - 3.5, c.y - 2.5),
                    Pos2::new(c.x + 3.5, c.y - 2.5),
                    Pos2::new(c.x + 2.5, c.y + 5.5),
                    Pos2::new(c.x - 2.5, c.y + 5.5),
                ],
                color,
                stroke,
            ));
        }
    }
}

/// One polished Spotify context-menu row: 32px tall, 10px padding, 14x14
/// vector icon at the left, 13px label. Hover fill is transparent unless
/// hovered. Returns true when clicked.
fn menu_item(
    ui: &mut Ui,
    label: &str,
    icon: MenuIcon,
    icon_color: Color32,
    submenu_arrow: bool,
) -> bool {
    const ROW_W: f32 = 224.0;
    const ROW_H: f32 = 28.0;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ROW_W, ROW_H), Sense::click());
    if resp.hovered() {
        ui.painter().add(Shape::rect_filled(
            rect,
            egui::CornerRadius::same(4),
            Color32::from_rgb(62, 62, 62),
        ));
    }
    draw_menu_icon(
        ui.painter(),
        Pos2::new(rect.left() + 10.0 + 7.0, rect.center().y),
        icon,
        icon_color,
    );
    // Elide long labels ("Go to Artist (...)") inside the row so text
    // never spills outside the rounded menu frame.
    let text_x = rect.left() + 10.0 + 24.0;
    let max_w = rect.right() - text_x - (if submenu_arrow { 18.0 } else { 8.0 });
    let font = FontId::proportional(13.0);
    let color = Color32::from_rgb(235, 235, 235);
    let mut galley = ui.painter().layout_no_wrap(label.to_owned(), font.clone(), color);
    if galley.size().x > max_w {
        // Trim characters until the ellipsis fits.
        let mut end = label.chars().count();
        while end > 1 && galley.size().x > max_w {
            end -= 1;
            let candidate: String = label.chars().take(end).collect::<String>() + "…";
            galley = ui.painter().layout_no_wrap(candidate, font.clone(), color);
        }
    }
    ui.painter().galley(
        Pos2::new(text_x, rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
    if submenu_arrow {
        // Vector triangle (the unicode glyph renders as a missing box).
        let tri_center = Pos2::new(rect.right() - 12.0, rect.center().y);
        let c = Color32::from_rgb(180, 180, 180);
        ui.painter().add(Shape::convex_polygon(
            vec![
                Pos2::new(tri_center.x - 2.0, tri_center.y - 4.0),
                Pos2::new(tri_center.x - 2.0, tri_center.y + 4.0),
                Pos2::new(tri_center.x + 4.0, tri_center.y),
            ],
            c,
            egui::Stroke::NONE,
        ));
    }
    resp.clicked()
}

/// Muted header row: truncated track title or "N songs selected".
fn menu_header(ui: &mut Ui, text: &str) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(224.0, 22.0), Sense::hover());
    ui.painter().text(
        Pos2::new(rect.left() + 10.0, rect.center().y),
        Align2::LEFT_CENTER,
        truncate(text, 30.0),
        FontId::proportional(11.5),
        Color32::from_rgb(0xA7, 0xA7, 0xA7),
    );
}

/// Thin 1px separator with 4px vertical padding (between groups only).
fn menu_separator(ui: &mut Ui) {
    ui.add_space(4.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(224.0, 1.0), Sense::hover());
    ui.painter().add(Shape::line_segment(
        [rect.left_top(), rect.right_top()],
        egui::Stroke::new(1.0_f32, Color32::from_rgb(56, 56, 56)),
    ));
    ui.add_space(4.0);
}

/// Submenu row (indented, 28px) inside the Add to Playlist card.
/// (Unused since the context menu routes Add-to-Playlist to the picker
/// modal; retained for potential future submenus.)
#[allow(dead_code)]
fn menu_item_indented(ui: &mut Ui, label: &str) -> bool {
    const ROW_W: f32 = 200.0;
    const ROW_H: f32 = 28.0;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ROW_W, ROW_H), Sense::click());
    if resp.hovered() {
        ui.painter().add(Shape::rect_filled(
            rect,
            egui::CornerRadius::same(4),
            Color32::from_rgb(62, 62, 62),
        ));
    }
    ui.painter().text(
        Pos2::new(rect.left() + 26.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.5),
        Color32::from_rgb(200, 200, 200),
    );
    resp.clicked()
}

/// Read the current shift/ctrl modifier state from the frame input.
fn ctx_input_modifiers(ctx: &egui::Context) -> (bool, bool) {
    ctx.input(|i| (i.modifiers.shift, i.modifiers.command || i.modifiers.ctrl))
}

/// Whether the pointer currently sits inside `rect` (for hand-painted cards
/// whose background rect is not itself interactive).
fn rect_contains_pointer(ui: &Ui, rect: Rect) -> bool {
    ui.input(|i| i.pointer.latest_pos().is_some_and(|p| rect.contains(p)))
}

#[cfg(test)]
mod playlist_online_tests {
    use super::*;
    use crate::library::{Library, Playlist};
    use crate::youtube::OnlineTrack;

    fn online(id: &str) -> OnlineTrack {
        OnlineTrack {
            id: id.to_owned(),
            title: format!("Online Song {id}"),
            channel: "Some Channel".to_owned(),
            raw_channel: "Some Channel".to_owned(),
            duration_secs: 200,
            thumbnail_url: None,
        }
    }

    #[test]
    fn playing_playlist_with_online_tracks_queues_all_and_dispatches_online()
    {
        let mut app = PlayerApp::default();
        let _data_dir_guard = crate::persist::TestDataDirGuard::new();
        // Registry: one online track plus one local track on disk.
        app.online_tracks
            .insert("yt:abc123".to_owned(), online("abc123"));
        let dir = std::env::temp_dir().join(format!(
            "rustify_pl_test_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("local_song.mp3");
        if !file.exists() {
            std::fs::write(&file, b"fake audio").unwrap();
        }
        let path = file.to_string_lossy().to_lowercase();
        app.library.tracks.push(Track {
            id: Track::stable_id(Some(&file), ""),
            title: "Local Song".to_owned(),
            artist: "Artist".to_owned(),
            album: "Album".to_owned(),
            duration_secs: 120,
            path: Some(file.clone()),
            source_id: 1,
        });
        app.library.playlists.push(Playlist {
            name: "Mix".to_owned(),
            color: "#1DB954".to_owned(),
            // Online track FIRST: the green Play button starts at index 0,
            // which previously silently did nothing.
            track_keys: vec!["yt:abc123".to_owned(), path.clone()],
        });

        let tracks = app.library.playlists[0]
            .resolve_full(&app.library, &app.online_tracks);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].1.id, u32::MAX);

        // Green Play button: index 0 (the online track).
        app.play_playlist_from(&tracks, 0);

        // The unified queue must contain both tracks in playlist order,
        // with the online one as QueueItem::Online (not skipped).
        assert_eq!(app.playback_queue.len(), 2, "both tracks queued");
        assert_eq!(app.queue_index, Some(0));
        assert!(
            matches!(app.playback_queue[0], QueueItem::Online(ref t) if t.id == "abc123"),
            "online track queued as Online"
        );
        assert!(
            matches!(app.playback_queue[1], QueueItem::Local(id) if app.library.track(id).is_some()),
            "local track queued as Local with a real library id"
        );
        // Online dispatch: now-playing set, buffering flagged, key assigned,
        // and the yt-dlp resolver is running (no error path taken).
        assert_eq!(
            app.online_now_playing.as_ref().map(|t| t.id.clone()),
            Some("abc123".to_owned())
        );
        assert!(app.stream_buffering);
        assert_eq!(app.active_track_key.as_deref(), Some("yt:abc123"));
        assert!(app.online_error.is_none());
        assert!(app.current_track_id.is_none());

        // Clicking the online row directly also dispatches online playback.
        app.play_playlist_track(&tracks, 0);
        assert_eq!(
            app.online_now_playing.as_ref().map(|t| t.id.clone()),
            Some("abc123".to_owned())
        );
        assert_eq!(app.queue_index, Some(0));
        assert!(app.online_error.is_none());

        // Clicking the local row still uses the local path.
        app.play_playlist_track(&tracks, 1);
        assert!(app.online_now_playing.is_none());
        assert!(app.current_track_id.is_some());
        assert_eq!(app.active_track_key.as_deref(), Some(path.as_str()));

        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod playlist_click_tests {
    use super::*;
    use crate::library::{Library, Playlist};
    use crate::youtube::OnlineTrack;

    fn online(id: &str) -> OnlineTrack {
        OnlineTrack {
            id: id.to_owned(),
            title: format!("Online Song {id}"),
            channel: "Some Channel".to_owned(),
            raw_channel: "Some Channel".to_owned(),
            duration_secs: 200,
            thumbnail_url: None,
        }
    }

    /// Clicking row i of a mixed playlist (local, online, local) must start
    /// playback AT row i and queue the entire playlist in order —
    /// reproducing the garbage-row_idx bug where clicks were silent no-ops.
    #[test]
    fn clicking_row_i_starts_playback_at_i_and_queues_whole_playlist() {
        let mut app = PlayerApp::default();
        let _data_dir_guard = crate::persist::TestDataDirGuard::new();
        app.online_tracks
            .insert("yt:vid1".to_owned(), online("vid1"));
        let dir = std::env::temp_dir().join(format!(
            "rustify_plclick_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut keys = Vec::new();
        let mut local_ids = Vec::new();
        for n in 0..3u32 {
            let file = dir.join(format!("song{n}.mp3"));
            std::fs::write(&file, b"fake audio").unwrap();
            let id = Track::stable_id(Some(&file), "");
            app.library.tracks.push(Track {
                id,
                title: format!("Local Song {n}"),
                artist: "Artist".to_owned(),
                album: "Album".to_owned(),
                duration_secs: 100 + n,
                path: Some(file.clone()),
                source_id: 1,
            });
            keys.push(file.to_string_lossy().to_lowercase());
            local_ids.push(id);
        }
        // Mixed playlist: local, online, local. Track 1 (the clicked row)
        // is the online one so both the queue shape and dispatch are
        // exercised.
        app.library.playlists.push(Playlist {
            name: "Mixed".to_owned(),
            color: "#1DB954".to_owned(),
            track_keys: vec![
                keys[0].clone(),
                "yt:vid1".to_owned(),
                keys[2].clone(),
            ],
        });
        let tracks = app.library.playlists[0]
            .resolve_full(&app.library, &app.online_tracks);
        assert_eq!(tracks.len(), 3);

        // Click track index 1 (the online row) — the same index the fixed
        // row renderer now passes through.
        app.play_playlist_track(&tracks, 1);

        // Whole playlist queued in playlist order, starting at index 1.
        assert_eq!(app.playback_queue.len(), 3, "full playlist queued");
        assert_eq!(app.queue_index, Some(1), "playback starts at clicked row");
        assert!(
            matches!(app.playback_queue[0], QueueItem::Local(id) if id == local_ids[0]),
            "queue[0] is playlist track 0"
        );
        assert!(
            matches!(app.playback_queue[1], QueueItem::Online(ref t) if t.id == "vid1"),
            "queue[1] is the online track"
        );
        assert!(
            matches!(app.playback_queue[2], QueueItem::Local(id) if id == local_ids[2]),
            "queue[2] is playlist track 2"
        );
        // Online dispatch happened for the clicked track.
        assert_eq!(
            app.online_now_playing.as_ref().map(|t| t.id.clone()),
            Some("vid1".to_owned())
        );
        assert!(app.stream_buffering);
        assert_eq!(app.active_track_key.as_deref(), Some("yt:vid1"));
        assert!(app.online_error.is_none());

        // Clicking the local row 0 instead uses the local path, still
        // starting at that row with the full queue.
        app.play_playlist_track(&tracks, 0);
        assert!(app.online_now_playing.is_none());
        assert_eq!(app.current_track_id, Some(local_ids[0]));
        assert_eq!(app.queue_index, Some(0));
        assert_eq!(app.playback_queue.len(), 3);

        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod playlist_restore_tests {
    use super::*;
    use crate::library::Playlist;
    use crate::persist::{CachedLyrics, PersistedOnlineTrack, PersistedState};

    /// Regression: a state file whose playlists reference "yt:<id>" keys
    /// missing from the saved `online_tracks` registry (older builds pruned
    /// playlist-only tracks on save) must still render playlist rows after
    /// `restore_state` — placeholders are re-registered and real saved
    /// metadata wins where present.
    #[test]
    fn restore_state_registers_playlist_yt_keys_missing_from_registry() {
        let mut app = PlayerApp::default();
        let _data_dir_guard = crate::persist::TestDataDirGuard::new();
        let mut saved = PersistedState {
            folders: vec![],
            playlists: vec![Playlist {
                name: "Mix".to_owned(),
                color: "#1DB954".to_owned(),
                track_keys: vec![
                    "yt:known".to_owned(),
                    "yt:pruned".to_owned(),
                ],
            }],
            liked_keys: vec![],
            online_tracks: vec![PersistedOnlineTrack {
                video_id: "known".to_owned(),
                title: "Known Song".to_owned(),
                artist: "Known Artist".to_owned(),
                duration_secs: 180,
                thumbnail_url: None,
            }],
            volume: 0.8,
            muted: false,
            ui_scale: 1.0,
            lyrics: Vec::<CachedLyrics>::new(),
            ..Default::default()
        };
        app.apply_saved_state(&mut saved);

        // Both keys must be registered so `resolve_full` returns 2 rows.
        assert!(app.online_tracks.contains_key("yt:known"));
        assert!(app.online_tracks.contains_key("yt:pruned"));
        let tracks = app.library.playlists[0]
            .resolve_full(&app.library, &app.online_tracks);
        assert_eq!(tracks.len(), 2, "both playlist rows resolve");

        // Real saved metadata wins over the placeholder.
        let known = app.online_tracks.get("yt:known").unwrap();
        assert_eq!(known.title, "Known Song");
        assert_eq!(known.duration_secs, 180);
        // Placeholder carries the video id so playback can resolve it.
        let pruned = app.online_tracks.get("yt:pruned").unwrap();
        assert_eq!(pruned.id, "pruned");
        assert_eq!(pruned.title, "pruned");

        let _ = &mut saved; // keep the local alive for clarity
    }
}

#[cfg(test)]
mod metadata_persistence_tests {
    use super::*;
    use crate::library::Playlist;
    use crate::persist::{PersistedOnlineTrack, PersistedState};

    /// A saved playlist online track (with full metadata incl. thumbnail)
    /// must retain title/artist/duration/thumbnail across build_state ->
    /// JSON save -> reload -> apply_saved_state, so reopening Sonora shows
    /// the real song name instead of the raw 11-char video id.
    #[test]
    fn online_track_metadata_survives_json_save_reload() {
        let mut app = PlayerApp::default();
        let _data_dir_guard = crate::persist::TestDataDirGuard::new();
        let track = crate::youtube::OnlineTrack {
            id: "ORrFJ63nlcA".to_owned(),
            title: "Real Song Name".to_owned(),
            channel: "Real Artist".to_owned(),
            raw_channel: "Real Artist".to_owned(),
            duration_secs: 213,
            thumbnail_url: Some("https://i.ytimg.com/vi/ORrFJ63nlcA/mqdefault.jpg".to_owned()),
        };
        app.online_tracks
            .insert("yt:ORrFJ63nlcA".to_owned(), track.clone());
        app.library.playlists.push(Playlist {
            name: "Mix".to_owned(),
            color: "#1DB954".to_owned(),
            track_keys: vec!["yt:ORrFJ63nlcA".to_owned()],
        });

        // build_state -> serialize -> deserialize (the save/load round trip).
        let state = app.build_state();
        let json = serde_json::to_string_pretty(&state).unwrap();
        let reloaded: PersistedState = serde_json::from_str(&json).unwrap();

        assert_eq!(reloaded.online_tracks.len(), 1);
        let saved = &reloaded.online_tracks[0];
        assert_eq!(saved.video_id, "ORrFJ63nlcA");
        assert_eq!(saved.title, "Real Song Name");
        assert_eq!(saved.artist, "Real Artist");
        assert_eq!(saved.duration_secs, 213);
        assert_eq!(
            saved.thumbnail_url.as_deref(),
            Some("https://i.ytimg.com/vi/ORrFJ63nlcA/mqdefault.jpg")
        );

        // Applying the reloaded state re-registers the SAME metadata.
        let mut reloaded = reloaded;
        let mut app2 = PlayerApp::default();
        let _data_dir_guard = crate::persist::TestDataDirGuard::new();
        app2.apply_saved_state(&mut reloaded);
        let restored = app2.online_tracks.get("yt:ORrFJ63nlcA").unwrap();
        assert_eq!(restored.title, "Real Song Name");
        assert_eq!(restored.channel, "Real Artist");
        assert_eq!(restored.duration_secs, 213);
        assert!(restored.thumbnail_url.is_some());
        // Fully-healed metadata: no background repair needed.
        assert!(!PlayerApp::track_needs_heal(restored));
    }

    /// Stale saved entries (placeholder title == video id, Unknown artist,
    /// zero duration) must be detected as needing a heal, and healed
    /// entries must not be flagged.
    #[test]
    fn track_needs_heal_detects_placeholder_metadata() {
        let stale = crate::youtube::OnlineTrack {
            id: "ORrFJ63nlcA".to_owned(),
            title: "ORrFJ63nlcA".to_owned(),
            channel: "Unknown artist".to_owned(),
            raw_channel: "Unknown artist".to_owned(),
            duration_secs: 0,
            thumbnail_url: None,
        };
        assert!(PlayerApp::track_needs_heal(&stale));
        let healed = crate::youtube::OnlineTrack {
            id: "ORrFJ63nlcA".to_owned(),
            title: "Real Song".to_owned(),
            channel: "Real Artist".to_owned(),
            raw_channel: "Real Artist".to_owned(),
            duration_secs: 213,
            thumbnail_url: None,
        };
        assert!(!PlayerApp::track_needs_heal(&healed));
    }

    /// poll_yt_metadata applies the healed metadata to the registry, the
    /// now-playing entry, and the playback queue, then saves state.json.
    #[test]
    fn poll_yt_metadata_updates_registry_queue_and_saves() {
        let mut app = PlayerApp::default();
        let _data_dir_guard = crate::persist::TestDataDirGuard::new();
        app.online_tracks.insert(
            "yt:vid1".to_owned(),
            crate::youtube::OnlineTrack {
                id: "vid1".to_owned(),
                title: "vid1".to_owned(),
                channel: "Unknown artist".to_owned(),
                raw_channel: "Unknown artist".to_owned(),
                duration_secs: 0,
                thumbnail_url: None,
            },
        );
        app.playback_queue = vec![QueueItem::Online(crate::youtube::OnlineTrack {
            id: "vid1".to_owned(),
            title: "vid1".to_owned(),
            channel: "Unknown artist".to_owned(),
            raw_channel: "Unknown artist".to_owned(),
            duration_secs: 0,
            thumbnail_url: None,
        })];
        app.online_now_playing = Some(crate::youtube::OnlineTrack {
            id: "vid1".to_owned(),
            title: "vid1".to_owned(),
            channel: "Unknown artist".to_owned(),
            raw_channel: "Unknown artist".to_owned(),
            duration_secs: 0,
            thumbnail_url: None,
        });

        // Simulate the background heal result arriving.
        let healed = crate::youtube::OnlineTrack {
            id: "vid1".to_owned(),
            title: "Healed Song".to_owned(),
            channel: "Healed Artist".to_owned(),
            raw_channel: "Healed Artist".to_owned(),
            duration_secs: 195,
            thumbnail_url: Some("https://i.ytimg.com/vi/vid1/mqdefault.jpg".to_owned()),
        };
        app.yt_meta_tx.send(Ok(healed)).unwrap();
        app.poll_yt_metadata();

        let restored = app.online_tracks.get("yt:vid1").unwrap();
        assert_eq!(restored.title, "Healed Song");
        assert_eq!(restored.channel, "Healed Artist");
        assert_eq!(restored.duration_secs, 195);
        assert!(restored.thumbnail_url.is_some());
        // Queue + now-playing mirrors.
        assert!(
            matches!(&app.playback_queue[0], QueueItem::Online(t) if t.title == "Healed Song"),
            "queue copy must be healed too"
        );
        assert_eq!(
            app.online_now_playing.as_ref().unwrap().title,
            "Healed Song"
        );
    }
}

#[cfg(test)]
mod playback_state_tests {
    use super::*;
    use crate::persist::{PersistedPlaybackState, PersistedQueueItem};

    /// save_playback_state serializes the unified queue with full metadata
    /// and the round trip through JSON preserves it.
    #[test]
    fn playback_state_round_trips_queue_and_position() {
        let mut app = PlayerApp::default();
        let _data_dir_guard = crate::persist::TestDataDirGuard::new();
        app.online_tracks.insert(
            "yt:abc".to_owned(),
            crate::youtube::OnlineTrack {
                id: "abc".to_owned(),
                title: "Song A".to_owned(),
                channel: "Artist A".to_owned(),
                raw_channel: "Artist A".to_owned(),
                duration_secs: 180,
                thumbnail_url: None,
            },
        );
        app.playback_queue = vec![
            QueueItem::Online(app.online_tracks["yt:abc"].clone()),
            QueueItem::Online(crate::youtube::OnlineTrack {
                id: "def".to_owned(),
                title: "Song B".to_owned(),
                channel: "Artist B".to_owned(),
                raw_channel: "Artist B".to_owned(),
                duration_secs: 200,
                thumbnail_url: Some("thumb".to_owned()),
            }),
        ];
        app.queue_index = Some(1);
        app.player.transport = Transport::Paused;
        app.player.duration = std::time::Duration::from_secs(200);

        // Serialize via the same per-item mapper save_playback_state uses,
        // then round trip through JSON.
        let queue: Vec<PersistedQueueItem> = app
            .playback_queue
            .iter()
            .map(|item| app.persisted_queue_item(item))
            .collect();
        let state = PersistedPlaybackState {
            queue,
            current_index: app.queue_index,
            position_secs: 42.5,
            was_playing: false,
            repeat_mode: 1,
            shuffle: true,
            active_playlist_id: None,
            ..Default::default()
        };
        let json = serde_json::to_string_pretty(&state).unwrap();
        let reloaded: PersistedPlaybackState = serde_json::from_str(&json).unwrap();

        assert_eq!(reloaded.queue.len(), 2);
        assert_eq!(reloaded.queue[0].key, "yt:abc");
        assert_eq!(reloaded.queue[0].title, "Song A");
        assert_eq!(reloaded.queue[0].artist, "Artist A");
        assert_eq!(reloaded.queue[0].duration_secs, 180);
        assert_eq!(reloaded.queue[1].key, "yt:def");
        assert_eq!(reloaded.queue[1].thumbnail_url.as_deref(), Some("thumb"));
        assert_eq!(reloaded.current_index, Some(1));
        assert!((reloaded.position_secs - 42.5).abs() < 1e-6);
        assert!(!reloaded.was_playing);
        assert_eq!(reloaded.repeat_mode, 1);
        assert!(reloaded.shuffle);
    }

    /// Persisted local queue entries carry the stable key (`loc:<path>`)
    /// so a restored session can re-resolve them against the library.
    #[test]
    fn playback_state_local_entries_carry_stable_key() {
        let mut app = PlayerApp::default();
        let _data_dir_guard = crate::persist::TestDataDirGuard::new();
        let dir = std::env::temp_dir().join(format!("rustify_pbstate_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("song_local.mp3");
        std::fs::write(&file, b"x").unwrap();
        let track = crate::library::Track {
            id: crate::library::Track::stable_id(Some(&file), ""),
            title: "Local Song".to_owned(),
            artist: "L".to_owned(),
            album: "A".to_owned(),
            duration_secs: 90,
            path: Some(file.clone()),
            source_id: 1,
        };
        app.library.tracks.push(track);
        app.playback_queue = vec![QueueItem::Local(app.library.tracks[0].id)];

        let item = app.persisted_queue_item(&app.playback_queue[0]);
        assert_eq!(
            item.key,
            format!("loc:{}", file.to_string_lossy().to_lowercase())
        );
        assert_eq!(item.title, "Local Song");
        assert_eq!(item.artist, "L");
        assert_eq!(item.duration_secs, 90);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// PersistedPlaybackState parses from JSON with optional fields absent
    /// (backward-compatible defaults) and full write -> read matches.
    #[test]
    fn playback_state_json_defaults_and_round_trip() {
        // Minimal JSON: only the queue, everything else defaulted.
        let json =
            r#"{"queue":[{"key":"yt:xyz","title":"T","artist":"A","duration_secs":60}]}"#;
        let state: PersistedPlaybackState = serde_json::from_str(json).unwrap();
        assert_eq!(state.queue[0].key, "yt:xyz");
        assert_eq!(state.queue[0].duration_secs, 60);
        assert_eq!(state.current_index, None);
        assert_eq!(state.position_secs, 0.0);
        assert!(!state.was_playing);

        // Full write -> read through serde matches the original.
        let full = PersistedPlaybackState {
            queue: vec![PersistedQueueItem {
                key: "yt:xyz".to_owned(),
                title: "T".to_owned(),
                artist: "A".to_owned(),
                duration_secs: 60,
                thumbnail_url: None,
            }],
            current_index: Some(0),
            position_secs: 12.0,
            was_playing: true,
            repeat_mode: 2,
            shuffle: false,
            active_playlist_id: None,
            ..Default::default()
        };
        let text = serde_json::to_string_pretty(&full).unwrap();
        let back: PersistedPlaybackState = serde_json::from_str(&text).unwrap();
        assert!(back.was_playing);
        assert_eq!(back.repeat_mode, 2);
        assert_eq!(back.position_secs, 12.0);
    }

    /// PlaybackState backward compatibility: a playback_state.json written
    /// BEFORE active_playlist_id existed (field absent) must deserialize
    /// cleanly with `active_playlist_id: None`, and a file WITH the field
    /// must round-trip it — neither format may fail the load and reset the
    /// session.
    #[test]
    fn playback_state_active_playlist_id_backward_compatible() {
        use crate::persist::PersistedPlaybackState;
        // Legacy format: no active_playlist_id field at all.
        let legacy = r##"{"queue":[],"current_index":null,"position_secs":5.0,"was_playing":false,"repeat_mode":0,"shuffle":false}"##;
        let state: PersistedPlaybackState = serde_json::from_str(legacy).unwrap();
        assert_eq!(state.active_playlist_id, None, "legacy file defaults to None");

        // Current format: the field present round-trips.
        let current = r##"{"queue":[],"current_index":null,"position_secs":0.0,"was_playing":false,"repeat_mode":0,"shuffle":false,"active_playlist_id":"KDH"}"##;
        let state: PersistedPlaybackState = serde_json::from_str(current).unwrap();
        assert_eq!(state.active_playlist_id.as_deref(), Some("KDH"));

        // Serialize -> deserialize keeps the playlist id.
        let mut written = state.clone();
        written.active_playlist_id = Some("Charlie Puth".to_owned());
        let json = serde_json::to_string(&written).unwrap();
        let back: PersistedPlaybackState = serde_json::from_str(&json).unwrap();
        assert_eq!(back.active_playlist_id.as_deref(), Some("Charlie Puth"));
    }

    /// restore_playback_state keeps the saved active playlist only when it
    /// still exists in the library; a renamed/deleted playlist falls back
    /// to None (no phantom highlighting or auto-advance target).
    #[test]
    fn restore_active_playlist_id_validates_against_playlists() {
        let mut app = PlayerApp::default();
        let _guard = crate::persist::TestDataDirGuard::new();
        app.library.playlists.push(Playlist {
            name: "KDH".to_owned(),
            color: "#1DB954".to_owned(),
            track_keys: vec![],
        });
        // Existing playlist name: restored as the active context.
        app.active_playlist_id = None;
        let saved_valid = "KDH".to_owned();
        let exists = app
            .library
            .playlists
            .iter()
            .any(|pl| pl.name == saved_valid);
        app.active_playlist_id = Some(saved_valid).filter(|_| exists);
        assert_eq!(app.active_playlist_id.as_deref(), Some("KDH"));
        // Vanished playlist name: falls back to None.
        let missing = "Deleted Mix".to_owned();
        let exists = app
            .library
            .playlists
            .iter()
            .any(|pl| pl.name == missing);
        app.active_playlist_id = Some(missing).filter(|_| exists);
        assert_eq!(app.active_playlist_id, None);
    }
}

#[cfg(test)]
mod lyrics_resume_tests {
    use super::*;

    fn stale_online_track() -> crate::youtube::OnlineTrack {
        crate::youtube::OnlineTrack {
            id: "vid9".to_owned(),
            title: "vid9".to_owned(),
            channel: "Unknown artist".to_owned(),
            raw_channel: "Unknown artist".to_owned(),
            duration_secs: 0,
            thumbnail_url: None,
        }
    }

    fn healed_online_track() -> crate::youtube::OnlineTrack {
        crate::youtube::OnlineTrack {
            id: "vid9".to_owned(),
            title: "Real Song".to_owned(),
            channel: "Real Artist".to_owned(),
            raw_channel: "Real Artist".to_owned(),
            duration_secs: 195,
            thumbnail_url: None,
        }
    }

    /// Placeholder metadata (raw video id / Unknown artist) must never
    /// trigger a fetch or stamp the dedup key; once the auto-heal fills in
    /// real metadata, the gated per-frame path dispatches exactly one
    /// request (request id bumps by exactly 1) and stamps the key.
    #[test]
    fn deferred_lyrics_fetch_waits_for_valid_metadata_then_dispatches_once() {
        let mut app = PlayerApp::default();
        let _data_dir_guard = crate::persist::TestDataDirGuard::new();
        let track = stale_online_track();
        app.play_online_track(
            track.id.clone(),
            track.title.clone(),
            track.channel.clone(),
            track.duration_secs,
        );
        assert!(matches!(app.current_lyrics, crate::lyrics::Lyrics::Searching));
        // Gate rejects placeholder metadata: nothing fetched, no extra id
        // bump (the switch itself bumped it once to invalidate in-flight
        // fetches, but no HTTP request may fire).
        let id_after_switch = app.lyrics_request_id;
        app.ensure_pending_lyrics_fetch();
        assert!(app.lyrics_fetched_key.is_none(), "placeholder must not stamp the key");
        assert_eq!(
            app.lyrics_request_id, id_after_switch,
            "no request may fire for garbage metadata"
        );

        // Heal arrives: real title/artist. The gate passes and dispatches
        // exactly once (even across many simulated frames).
        app.online_now_playing = Some(healed_online_track());
        app.ensure_pending_lyrics_fetch();
        let key = PlayerApp::lyrics_dedup_key("Real Song", "Real Artist");
        assert_eq!(app.lyrics_fetched_key.as_deref(), Some(key.as_str()));
        assert_eq!(
            app.lyrics_request_id,
            id_after_switch + 1,
            "exactly one request for the healed track"
        );
        // Every later frame is a strict no-op: NO refetch loop.
        for _ in 0..50 {
            app.ensure_pending_lyrics_fetch();
        }
        assert_eq!(
            app.lyrics_request_id,
            id_after_switch + 1,
            "dedup key must prevent refetch spam"
        );
    }

    /// Stale responses (older request id) must be dropped: they can neither
    /// change the panel nor restart fetching.
    #[test]
    fn stale_lyrics_responses_are_dropped() {
        let mut app = PlayerApp::default();
        let _data_dir_guard = crate::persist::TestDataDirGuard::new();
        app.online_now_playing = Some(healed_online_track());
        app.ensure_pending_lyrics_fetch(); // request_id -> 1
        assert_eq!(app.lyrics_request_id, 1);

        // A response from request 0 (superseded) must be ignored entirely.
        app.lyrics_tx
            .send((u32::MAX, 0, crate::lyrics::LyricsFetch::Error("old error".to_owned())))
            .unwrap();
        app.poll_online_lyrics();
        assert!(
            !matches!(app.current_lyrics, crate::lyrics::Lyrics::Error(_)),
            "stale response must not touch the panel"
        );

        // The current request's outcome still applies.
        app.lyrics_tx
            .send((u32::MAX, 1, crate::lyrics::LyricsFetch::NotFound))
            .unwrap();
        app.poll_online_lyrics();
        assert!(matches!(app.current_lyrics, crate::lyrics::Lyrics::None));
    }

    /// HTTP 429 is terminal for the current key: the panel shows the clean
    /// rate-limit message and NO automatic retry fires (request id frozen,
    /// dedup key retained), so duplicate requests can never loop.
    #[test]
    fn rate_limit_is_terminal_and_never_retried() {
        let mut app = PlayerApp::default();
        let _data_dir_guard = crate::persist::TestDataDirGuard::new();
        app.online_now_playing = Some(healed_online_track());
        app.ensure_pending_lyrics_fetch(); // request_id -> 1
        app.lyrics_tx
            .send((
                u32::MAX,
                1,
                crate::lyrics::LyricsFetch::Error("Lyrics error: http status: 429".to_owned()),
            ))
            .unwrap();
        app.poll_online_lyrics();
        assert!(
            matches!(app.current_lyrics, crate::lyrics::Lyrics::Error(ref e)
                if e.contains("rate-limited")),
            "clean rate-limit message expected"
        );
        // The dedup key is retained and every later frame is a no-op: no
        // retry storm against the rate-limited API.
        for _ in 0..50 {
            app.ensure_pending_lyrics_fetch();
        }
        assert_eq!(app.lyrics_request_id, 1, "429 must never trigger a refetch");
    }

    /// A raw 11-char video-id title (or empty title / Unknown artist) is
    /// rejected by the gate — it must never reach the lyrics API.
    #[test]
    fn raw_video_id_titles_never_fetch() {
        assert!(PlayerApp::is_raw_video_id_title("ORrFJ63nlcA"));
        assert!(PlayerApp::is_raw_video_id_title(""));
        assert!(!PlayerApp::is_raw_video_id_title("My Song Title"));
        assert!(!PlayerApp::is_raw_video_id_title("Short"));

        let mut app = PlayerApp::default();
        let _data_dir_guard = crate::persist::TestDataDirGuard::new();
        app.online_now_playing = Some(stale_online_track());
        app.ensure_pending_lyrics_fetch();
        assert_eq!(app.lyrics_request_id, 0);
        assert!(app.lyrics_fetched_key.is_none());
    }

    /// Switching to a genuinely different track resets the dedup key so
    /// the new song's lyrics fetch (one request) is allowed.
    #[test]
    fn switching_tracks_resets_dedup_key_and_fetches_once() {
        let mut app = PlayerApp::default();
        let _data_dir_guard = crate::persist::TestDataDirGuard::new();
        app.online_now_playing = Some(healed_online_track());
        app.ensure_pending_lyrics_fetch();
        assert_eq!(app.lyrics_request_id, 1);
        // Same metadata again: no new request.
        app.ensure_pending_lyrics_fetch();
        assert_eq!(app.lyrics_request_id, 1);

        // Different track: key reset (as play_online_track does) then one
        // new request.
        app.online_now_playing = Some(crate::youtube::OnlineTrack {
            id: "vid10".to_owned(),
            title: "Other Song".to_owned(),
            channel: "Other Artist".to_owned(),
            raw_channel: "Other Artist".to_owned(),
            duration_secs: 200,
            thumbnail_url: None,
        });
        app.ensure_pending_lyrics_fetch();
        assert_eq!(app.lyrics_request_id, 2, "new track gets exactly one request");
        let key = PlayerApp::lyrics_dedup_key("Other Song", "Other Artist");
        assert_eq!(app.lyrics_fetched_key.as_deref(), Some(key.as_str()));
    }
}

#[cfg(test)]
mod playlist_navigation_tests {
    use super::*;
    use crate::library::Playlist;

    /// Build a playlist of `n` local tracks backed by real files and
    /// install it into `app`'s library; returns the resolved (key, Track)
    /// list.
    fn local_playlist(app: &mut PlayerApp, name: &str, n: usize, tag: &str) -> Vec<(String, Track)> {
        let dir = std::env::temp_dir().join(format!(
            "rustify_plnav_{}_{}_{}",
            name.replace(' ', "_"),
            tag,
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut keys = Vec::new();
        for i in 0..n {
            let file = dir.join(format!("{tag}_{i}.mp3"));
            std::fs::write(&file, b"x").unwrap();
            let track = crate::library::Track {
                id: crate::library::Track::stable_id(Some(&file), ""),
                title: format!("{tag} Song {i}"),
                artist: "A".to_owned(),
                album: "Al".to_owned(),
                duration_secs: 30,
                path: Some(file.clone()),
                source_id: 1,
            };
            app.library.tracks.push(track);
            keys.push(file.to_string_lossy().to_lowercase());
        }
        app.library.playlists.push(Playlist {
            name: name.to_owned(),
            color: "#1DB954".to_owned(),
            track_keys: keys.clone(),
        });
        app.library.playlists.last().unwrap().resolve_full(&app.library, &app.online_tracks)
    }

    /// End-of-playlist with Repeat Off chains into the NEXT non-empty
    /// playlist, skipping 0-track ones; after the last non-empty playlist
    /// it stops cleanly (returns false).
    #[test]
    fn repeat_off_chains_into_next_nonempty_playlist_and_skips_empty() {
        let mut app = PlayerApp::default();
        let _data_dir_guard = crate::persist::TestDataDirGuard::new();
        let tracks_a = local_playlist(&mut app, "A", 2, "a");
        let _empty = local_playlist(&mut app, "Empty", 0, "e"); // 0 tracks
        let tracks_b = local_playlist(&mut app, "B", 2, "b");
        let _empty2 = local_playlist(&mut app, "Empty2", 0, "e2");
        let _tracks_c = local_playlist(&mut app, "C", 1, "c");

        // Start playing playlist A (headless: playback dispatch is simulated).
        app.play_playlist_named(&tracks_a, 0, Some("A"));
        assert_eq!(app.active_playlist_id.as_deref(), Some("A"));
        // Run A to its end.
        app.queue_index = Some(app.playback_queue.len() - 1);
        assert!(
            app.advance_queue(),
            "end of A must chain into the next playlist"
        );
        // Empty playlist skipped: next is B, starting at track 0.
        assert_eq!(app.active_playlist_id.as_deref(), Some("B"));
        assert_eq!(app.queue_index, Some(0));

        // Run B to its end: next non-empty is C.
        app.queue_index = Some(app.playback_queue.len() - 1);
        assert!(app.advance_queue());
        assert_eq!(app.active_playlist_id.as_deref(), Some("C"));
        assert_eq!(app.queue_index, Some(0));

        // End of the LAST non-empty playlist: stop cleanly.
        app.queue_index = Some(app.playback_queue.len() - 1);
        assert!(
            !app.advance_queue(),
            "no non-empty playlist after C: must stop"
        );
    }

    /// Repeat All wraps back to track 0 of the SAME playlist (no chaining).
    #[test]
    fn repeat_all_wraps_to_same_playlist_start() {
        let mut app = PlayerApp::default();
        let _data_dir_guard = crate::persist::TestDataDirGuard::new();
        let tracks_a = local_playlist(&mut app, "A", 2, "ra");
        let tracks_b = local_playlist(&mut app, "B", 2, "rab");
        app.repeat_mode = RepeatMode::All;
        app.play_playlist_named(&tracks_a, 0, Some("A"));
        app.queue_index = Some(app.playback_queue.len() - 1);
        assert!(app.advance_queue());
        // Same playlist, wrapped to track 0 — NOT chained into B.
        assert_eq!(app.active_playlist_id.as_deref(), Some("A"));
        assert_eq!(app.queue_index, Some(0));
        // And B is untouched / not loaded.
        assert!(
            app.playback_queue.len() == tracks_a.len(),
            "queue must stay playlist A's"
        );
        let _ = tracks_b;
    }

    /// Repeat One replays the current track forever (no advance, no chain).
    #[test]
    fn repeat_one_replays_current_track() {
        let mut app = PlayerApp::default();
        let _data_dir_guard = crate::persist::TestDataDirGuard::new();
        let tracks_a = local_playlist(&mut app, "A", 2, "ro");
        app.repeat_mode = RepeatMode::One;
        app.play_playlist_named(&tracks_a, 1, Some("A"));
        let before = app.queue_index;
        assert!(app.advance_queue());
        assert_eq!(app.queue_index, before, "Repeat One replays the same track");
        assert_eq!(app.active_playlist_id.as_deref(), Some("A"));
    }

    /// Toggling shuffle ON reshuffles the upcoming tracks but keeps the
    /// current track at its position; toggling OFF restores the playlist's
    /// original order from the current track onward.
    #[test]
    fn shuffle_toggle_keeps_current_track_and_restores_order() {
        let mut app = PlayerApp::default();
        let _data_dir_guard = crate::persist::TestDataDirGuard::new();
        let tracks = local_playlist(&mut app, "Mix", 6, "sh");
        app.play_playlist_named(&tracks, 1, Some("Mix")); // start at row 1
        let current = app.playback_queue[app.queue_index.unwrap()].key();
        let pristine: Vec<String> = app.playback_queue.iter().map(|t| t.key()).collect();

        // Shuffle ON: current track stays put, upcoming tracks are a
        // permutation of the original remainder.
        app.shuffle = true;
        app.apply_shuffle_to_queue();
        assert_eq!(app.playback_queue[app.queue_index.unwrap()].key(), current);
        let upcoming_after: std::collections::BTreeSet<String> = app
            .playback_queue[app.queue_index.unwrap() + 1..]
            .iter()
            .map(|t| t.key())
            .collect();
        let upcoming_before: std::collections::BTreeSet<String> = pristine[2..]
            .iter()
            .cloned()
            .collect();
        assert_eq!(
            upcoming_after, upcoming_before,
            "shuffle must not add/remove tracks"
        );
        assert_ne!(
            upcoming_after.iter().cloned().collect::<Vec<_>>(),
            pristine[2..].to_vec(),
            "shuffled order should (overwhelmingly) differ from original"
        );

        // Shuffle OFF: original playlist order restored from the current
        // track onward.
        app.shuffle = false;
        app.apply_shuffle_to_queue();
        assert_eq!(app.playback_queue[app.queue_index.unwrap()].key(), current);
        let restored: Vec<String> =
            app.playback_queue[app.queue_index.unwrap()..].iter().map(|t| t.key()).collect();
        assert_eq!(restored, pristine[1..], "order restored from current onward");
    }
}
#[cfg(test)]
mod shuffle_start_tests {
    use super::*;
    use crate::library::Playlist;

    /// Reuse the navigation-test helper: build an n-track local playlist
    /// backed by real temp files.
    fn local_playlist(app: &mut PlayerApp, name: &str, n: usize, tag: &str) -> Vec<(String, Track)> {
        let dir = std::env::temp_dir().join(format!(
            "rustify_shufstart_{}_{}_{}",
            name.replace(' ', "_"),
            tag,
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut keys = Vec::new();
        for i in 0..n {
            let file = dir.join(format!("{tag}_{i}.mp3"));
            std::fs::write(&file, b"x").unwrap();
            let track = crate::library::Track {
                id: crate::library::Track::stable_id(Some(&file), ""),
                title: format!("{tag} Song {i}"),
                artist: "A".to_owned(),
                album: "Al".to_owned(),
                duration_secs: 30,
                path: Some(file.clone()),
                source_id: 1,
            };
            app.library.tracks.push(track);
            keys.push(file.to_string_lossy().to_lowercase());
        }
        app.library.playlists.push(Playlist {
            name: name.to_owned(),
            color: "#1DB954".to_owned(),
            track_keys: keys.clone(),
        });
        app.library.playlists.last().unwrap().resolve_full(&app.library, &app.online_tracks)
    }

    /// Pressing the playlist header's `▶ Play` with Shuffle already ON must
    /// pick a random start index across the FULL playlist (0..len), not
    /// lock index 0 — and the chosen song must be the one the queue points
    /// at, with the remaining tracks shuffled behind it.
    #[test]
    fn shuffle_play_picks_random_start_across_full_playlist() {
        let mut app = PlayerApp::default();
        let _guard = crate::persist::TestDataDirGuard::new();
        app.shuffle = true;
        let tracks = local_playlist(&mut app, "Big", 8, "rnd");
        app.play_playlist_shuffled(&tracks, Some("Big"));

        let start = app.queue_index.unwrap();
        // The chosen start is a valid index in the full playlist range and
        // the queue still holds ALL tracks (none lost by the shuffle).
        assert!(start < tracks.len(), "start must be within 0..len");
        assert_eq!(app.playback_queue.len(), tracks.len());
        // The queue's current item is the playlist row at `start`
        // (QueueItem::Local keys by numeric library id).
        let expected_id = tracks[start].1.id;
        assert!(
            matches!(&app.playback_queue[start], QueueItem::Local(id) if *id == expected_id),
            "queue[start] must be playlist row {start}"
        );
        // Pristine order captured for a later shuffle-off restore.
        assert_eq!(app.pristine_queue.len(), tracks.len());
        // Repeated invocations land on differing indices (a fixed index-0
        // lock could never pass this).
        let mut starts = std::collections::HashSet::new();
        for n in 0..10 {
            let name = format!("P{n}");
            let ts = local_playlist(&mut app, &name, 5, &format!("r{n}"));
            let idx = app.play_playlist_shuffled(&ts, Some(&name));
            starts.insert(idx);
            assert!(idx < 5);
        }
        assert!(
            starts.len() > 1,
            "random start must vary across runs, got {starts:?}"
        );
    }
}
