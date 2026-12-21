//! App-state persistence: everything worth keeping across restarts (added
//! folders, custom playlists, liked tracks, volume/mute, cached online
//! lyrics) serialized to `%APPDATA%\Sonora\state.json`, falling back to
//! `./rustify_state.json` when `APPDATA` is unavailable.

use serde::{Deserialize, Serialize};

/// One cached online-lyrics entry, keyed by the track's stable key so the
/// cache survives rescans and restarts.
#[derive(Serialize, Deserialize)]
pub struct CachedLyrics {
    pub key: String,
    pub lyrics: crate::lyrics::Lyrics,
}

/// A remembered online (YouTube) track: identified by video id, playable
/// directly by re-streaming, and referenceable from Liked Songs and
/// playlists via the `"yt:<id>"` key.
#[derive(Serialize, Deserialize, Clone)]
pub struct PersistedOnlineTrack {
    pub video_id: String,
    pub title: String,
    pub artist: String,
    pub duration_secs: u32,
    /// Thumbnail URL, persisted so playlist/liked rows keep their artwork
    /// across restarts without a network round-trip.
    #[serde(default)]
    pub thumbnail_url: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
pub struct PersistedState {
    /// Absolute paths of user-added music folders; rescanned on startup.
    #[serde(default)]
    pub folders: Vec<String>,
    /// Custom playlists (name, color, track_keys).
    #[serde(default)]
    pub playlists: Vec<crate::library::Playlist>,
    /// Liked track keys (`Track::stable_key()` or `"yt:<id>"`), in like order.
    #[serde(default)]
    pub liked_keys: Vec<String>,
    /// Online (YouTube) tracks referenced by liked keys / playlists.
    #[serde(default)]
    pub online_tracks: Vec<PersistedOnlineTrack>,
    #[serde(default = "default_volume")]
    pub volume: f32,
    #[serde(default)]
    pub muted: bool,
    /// Global UI text scale (1.1 = 110% default; 0.80..=1.50).
    #[serde(default = "default_ui_scale")]
    pub ui_scale: f32,
    /// Selected audio output device name (`None` = System Default). Restored
    /// on startup so the user's speaker/headphone choice survives restarts.
    #[serde(default)]
    pub output_device: Option<String>,
    /// Radio session memory: last page, tuned station, and whether it was
    /// playing when the app closed (auto-rejoined on the next launch).
    #[serde(default)]
    pub last_radio_station_id: Option<String>,
    #[serde(default)]
    pub last_radio_playing: bool,
    /// Offline lyrics cache from LRCLIB fetches.
    #[serde(default)]
    pub lyrics: Vec<CachedLyrics>,
    /// Lyrics-cache schema version. Entries persisted by an older build
    /// (before candidate validation + the CJK gate existed) may hold
    /// wrong-song matches; `load_state` drops the whole lyrics table when
    /// this file's version is below LYRICS_CACHE_VERSION, so poisoned
    /// entries can never be served again. Current writes always stamp the
    /// current version.
    #[serde(default)]
    pub lyrics_cache_version: u32,
    /// Followed artist names (clean, " - Topic" stripped) persisted in
    /// follow order. `#[serde(default)]` so older state.json files load
    /// with an empty list — zero data loss.
    #[serde(default)]
    pub followed_artists: Vec<String>,
    /// Followed artist avatar URLs as (clean name, url) pairs — lets the
    /// Followed Artists grid render every card's photo without keeping
    /// full artist profiles in RAM. `#[serde(default)]` so older
    /// state.json files load with an empty list.
    #[serde(default)]
    pub followed_avatar_urls: Vec<(String, String)>,
}

fn default_ui_scale() -> f32 {
    // Default text size is 110%; only a previously-saved custom scale
    // overrides it.
    1.1
}

fn default_volume() -> f32 {
    0.8
}

/// The app's data directory: `%APPDATA%\Sonora` (created on demand), or the
/// current directory when `APPDATA` is unavailable (portable fallback).
/// Tests set `SONORA_DATA_DIR` to a process-unique temp dir so `cargo test`
/// can NEVER touch the real user data.
/// Test-only sandbox root: set once by the first `TestDataDirGuard` and
/// NEVER cleared for the rest of the process, so concurrent tests cannot
/// race the path back to the real user data directory.
#[cfg(test)]
static TEST_DATA_OVERRIDE: std::sync::OnceLock<std::path::PathBuf> =
    std::sync::OnceLock::new();

/// Current test sandbox path, if a guard has installed one.
#[cfg(test)]
fn test_data_override() -> Option<std::path::PathBuf> {
    TEST_DATA_OVERRIDE.get().cloned()
}

fn data_dir() -> std::path::PathBuf {
    // Test sandbox override, checked FIRST. This is a process-wide static
    // (not an env var) because tests run in PARALLEL on separate threads:
    // an env var set by one test's guard and removed by another's drop
    // left windows where save_state() wrote to the REAL %APPDATA%\Sonora
    // (the "Mix"/known/pruned contamination bug). Once any test guard is
    // created, every persistence call in this process lands in the sandbox
    // for the entire test run.
    #[cfg(test)]
    if let Some(dir) = test_data_override() {
        let _ = std::fs::create_dir_all(&dir);
        return dir;
    }
    if let Ok(dir) = std::env::var("SONORA_DATA_DIR") {
        if !dir.is_empty() {
            let path = std::path::PathBuf::from(&dir);
            let _ = std::fs::create_dir_all(&path);
            return path;
        }
    }
    match std::env::var("APPDATA") {
        Ok(appdata) if !appdata.is_empty() => {
            let dir = std::path::PathBuf::from(appdata).join("Sonora");
            let _ = std::fs::create_dir_all(&dir);
            dir
        }
        _ => std::path::PathBuf::from("."),
    }
}

/// One-time migration: when `data_dir` has no `state.json` yet, copy legacy
/// files from the old locations — the previous `%APPDATA%\rustify-player`
/// directory, the executable's directory, or the current working directory
/// — so existing playlists/likes/volume survive the move. Skipped entirely
/// under `SONORA_DATA_DIR` (tests must never read user data either).
fn migrate_legacy_files() {
    if std::env::var("SONORA_DATA_DIR").map(|d| !d.is_empty()).unwrap_or(false) {
        return;
    }
    let target = data_dir().join("state.json");
    if target.exists() {
        return;
    }
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.is_empty() {
            candidates.push(
                std::path::PathBuf::from(appdata)
                    .join("rustify-player")
                    .join("state.json"),
            );
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            candidates.push(parent.join("rustify_state.json"));
            candidates.push(parent.join("state.json"));
        }
    }
    candidates.push(std::path::PathBuf::from("./rustify_state.json"));
    candidates.push(std::path::PathBuf::from("./state.json"));
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("rustify_state.json"));
        candidates.push(cwd.join("state.json"));
    }
    for candidate in candidates {
        if candidate.is_file() {
            if std::fs::copy(&candidate, &target).is_ok() {
                eprintln!(
                    "persist: migrated {} -> {}",
                    candidate.display(),
                    target.display()
                );
                return;
            }
        }
    }
}

/// Preferred state file location, or the portable fallback path.
pub fn state_path() -> std::path::PathBuf {
    data_dir().join("state.json")
}

/// Bump when the lyrics-fetch validation changes in a way that can make
/// previously cached entries wrong-song matches: loading a state file with
/// a lower version discards the persisted lyrics table entirely (they are
/// re-fetched under the new rules). v2 = CJK gate + artist/duration
/// validation introduced (purges entries saved by the unvalidated fetcher).
pub const LYRICS_CACHE_VERSION: u32 = 2;

/// Load persisted state; `None` when no readable state file exists yet, so
/// the caller keeps its built-in demo content on first launch.
pub fn load_state() -> Option<PersistedState> {
    migrate_legacy_files();
    let path = state_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(_) => return None,
    };
    match serde_json::from_str::<PersistedState>(&text) {
        Ok(mut state) => {
            // Lyrics cache purge: entries from an older schema were fetched
            // without the candidate validation / CJK gate and may be
            // wrong-song matches. Drop them once; the next save stamps the
            // current version.
            if state.lyrics_cache_version < LYRICS_CACHE_VERSION {
                if !state.lyrics.is_empty() {
                    eprintln!(
                        "persist: discarding {} pre-v{} lyrics cache entries (stale validation rules)",
                        state.lyrics.len(),
                        LYRICS_CACHE_VERSION
                    );
                }
                state.lyrics.clear();
                state.lyrics_cache_version = LYRICS_CACHE_VERSION;
            }
            Some(state)
        }
        Err(err) => {
            // NEVER silently fall back with the bad file still in place:
            // quarantine it under a timestamped name (both to preserve the
            // user's data for manual recovery and to make the corruption
            // visible), then report no state. The file on disk is left
            // untouched — nothing overwrites it until the next successful
            // in-app save.
            let quarantine = path.with_extension(format!(
                "json.corrupt.{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            ));
            if let Err(rename_err) = std::fs::rename(&path, &quarantine) {
                eprintln!(
                    "persist: state.json unparseable ({err}) and could not be quarantined: {rename_err}"
                );
            } else {
                eprintln!(
                    "persist: state.json unparseable ({err}) — quarantined as {}",
                    quarantine.display()
                );
            }
            None
        }
    }
}

/// Write the state atomically: the JSON is written to `state.json.tmp`,
/// flushed to disk, then renamed over `state.json` (atomic on Windows NTFS
/// and POSIX alike) so a crash or forced kill mid-write can never leave a
/// half-written file. The previous good state is kept as `state.json.bak`
/// before the rename. Failures are logged, never fatal.
pub fn save_state(state: &PersistedState) {
    let path = state_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let json = match serde_json::to_string_pretty(state) {
        Ok(json) => json,
        Err(err) => {
            eprintln!("persist: cannot serialize state: {err}");
            return;
        }
    };
    let tmp = path.with_extension("json.tmp");
    {
        let mut file = match std::fs::File::create(&tmp) {
            Ok(file) => file,
            Err(err) => {
                eprintln!("persist: cannot write {}: {err}", tmp.display());
                return;
            }
        };
        use std::io::Write;
        if let Err(err) = file.write_all(json.as_bytes()).and_then(|_| file.sync_all()) {
            eprintln!("persist: cannot flush {}: {err}", tmp.display());
            return;
        }
    }
    // Keep one generation of the previous good file as a .bak.
    if path.is_file() {
        let _ = std::fs::copy(&path, path.with_extension("json.bak"));
    }
    if let Err(err) = std::fs::rename(&tmp, &path) {
        eprintln!("persist: cannot finalize {}: {err}", path.display());
    }
}

// ---------------------------------------------------------------------------
// Playback session state (last queue + position), for reopen resume.
// ---------------------------------------------------------------------------

/// One queued track in the saved playback session: enough metadata to
/// rebuild the queue and dispatch playback without a network round-trip.
#[derive(Serialize, Deserialize, Clone)]
pub struct PersistedQueueItem {
    /// `"loc:<stable track key>"` for local tracks, `"yt:<video id>"` for
    /// online ones. Local resolution against the restored library happens
    /// on load; online tracks carry their full metadata inline.
    pub key: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub duration_secs: u32,
    #[serde(default)]
    pub thumbnail_url: Option<String>,
}

/// What was playing when the app last closed, persisted to
/// `playback_state.json` beside `state.json`.
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct PersistedPlaybackState {
    #[serde(default)]
    pub queue: Vec<PersistedQueueItem>,
    #[serde(default)]
    pub current_index: Option<usize>,
    /// Playback position of the current track at save time, in seconds.
    #[serde(default)]
    pub position_secs: f64,
    /// True when the track was actively playing (auto-resume on startup).
    #[serde(default)]
    pub was_playing: bool,
    #[serde(default)]
    pub repeat_mode: u8,
    #[serde(default)]
    pub shuffle: bool,
    /// Playlist the active queue was built from (playlist NAME), so
    /// Next/Shuffle/Repeat and the end-of-playlist auto-advance chain
    /// continue working after a restart. Defaults to None for older
    /// playback_state.json files (backward compatible).
    #[serde(default)]
    pub active_playlist_id: Option<String>,
    /// Last window size / position / maximized state, so Sonora reopens
    /// with the geometry the user left it in. `None` / false on first run
    /// (the caller applies its 1280x800 default). All `#[serde(default)]`
    /// for backwards compatibility with older playback_state.json files.
    #[serde(default)]
    pub window_width: Option<f32>,
    #[serde(default)]
    pub window_height: Option<f32>,
    #[serde(default)]
    pub window_x: Option<f32>,
    #[serde(default)]
    pub window_y: Option<f32>,
    #[serde(default)]
    pub window_maximized: bool,
    /// Stream URL of the track that was active at save time, cached so a
    /// restart + Play resolves instantly (no yt-dlp round-trip) while the
    /// signed googlevideo URL is still valid.
    #[serde(default)]
    pub restored_stream_url: Option<String>,
    /// Unix-seconds expiry parsed from the URL's `expire=` query
    /// parameter; the cached URL is only reused while it is still >5min
    /// in the future.
    #[serde(default)]
    pub restored_stream_expires_at: Option<u64>,
}

/// Preferred playback-state file location (same directory as `state.json`).
pub fn playback_state_path() -> std::path::PathBuf {
    data_dir().join("playback_state.json")
}

/// Load the saved playback session; `None` when no readable file exists.
pub fn load_playback_state() -> Option<PersistedPlaybackState> {
    let path = playback_state_path();
    let text = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Write the playback session ATOMICALLY: the JSON goes to
/// `playback_state.json.tmp` first, then a single `std::fs::rename`
/// replaces the real file. Windows shutdown can kill the process at any
/// instant — with a plain in-place write, dying mid-write truncates or
/// wipes the file; with the rename, the previous good state always
/// survives. Failures are logged, never fatal.
pub fn save_playback_state(state: &PersistedPlaybackState) {
    let path = playback_state_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp_path = path.with_extension("json.tmp");
    let json = match serde_json::to_string_pretty(state) {
        Ok(json) => json,
        Err(err) => {
            eprintln!("persist: cannot serialize playback state: {err}");
            return;
        }
    };
    // Write the temp file fully (closing it flushes to the OS), then swap
    // it into place with one rename. If the process dies anywhere before
    // the rename, the real file is untouched; if it dies during the
    // rename, either the old or the new complete file is on disk.
    if let Err(err) = std::fs::write(&tmp_path, json) {
        eprintln!("persist: cannot write {}: {err}", tmp_path.display());
        return;
    }
    if let Err(err) = std::fs::rename(&tmp_path, &path) {
        eprintln!(
            "persist: cannot rename {} -> {}: {err}",
            tmp_path.display(),
            path.display()
        );
    }
}

/// Test-only: redirect the persistence directory to a process-unique temp
/// folder and clean it up on drop. Every `#[cfg(test)]` that constructs a
/// `PlayerApp` or triggers a save MUST hold one of these guards, so unit
/// tests can never read or write the real `%APPDATA%\Sonora`.
#[cfg(test)]
pub struct TestDataDirGuard {
    dir: std::path::PathBuf,
}

#[cfg(test)]
impl TestDataDirGuard {
    pub fn new() -> Self {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sonora_test_data_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        // Install the process-wide sandbox ONCE. First guard wins; later
        // guards reuse the same root so parallel tests all stay inside the
        // sandbox. The legacy env var is still set for any code reading it
        // directly, but data_dir() consults the static first.
        let _ = TEST_DATA_OVERRIDE.set(dir.clone());
        #[allow(unused_unsafe)]
        unsafe {
            std::env::set_var("SONORA_DATA_DIR", &dir);
        }
        Self { dir }
    }
}

#[cfg(test)]
impl Drop for TestDataDirGuard {
    fn drop(&mut self) {
        // Deliberately do NOT clear TEST_DATA_OVERRIDE: dropping one
        // guard must never re-open the real %APPDATA% for other threads
        // still running tests. Only the env var is cleared.
        #[allow(unused_unsafe)]
        unsafe {
            std::env::remove_var("SONORA_DATA_DIR");
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
impl Default for TestDataDirGuard {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod migration_tests {
    use super::*;

    /// An older/minimal playlist JSON (missing `color` / `track_keys`,
    /// extra unknown fields) must deserialize cleanly with defaults —
    /// never fail the whole state load and reset playlists to empty.
    #[test]
    fn legacy_playlist_json_migrates_with_defaults() {
        // Pre-color era format: only name + track_keys.
        let old = r##"{"playlists":[{"name":"Old Mix","track_keys":["a.mp3"]}]}"##;
        let state: PersistedState = serde_json::from_str(old).unwrap();
        assert_eq!(state.playlists.len(), 1);
        assert_eq!(state.playlists[0].name, "Old Mix");
        assert_eq!(state.playlists[0].track_keys, vec!["a.mp3"]);
        assert_eq!(state.playlists[0].color, "#1DB954", "color defaulted");

        // Pre-track_keys era: playlists existed before keys were tracked.
        let older = r##"{"playlists":[{"name":"Ancient","color":"#FF0000"}]}"##;
        let state: PersistedState = serde_json::from_str(older).unwrap();
        assert_eq!(state.playlists[0].track_keys, Vec::<String>::new());
        assert_eq!(state.playlists[0].color, "#FF0000");

        // Unknown/extra fields must be ignored, not rejected.
        let future = r##"{"playlists":[{"name":"F","color":"#123456","track_keys":[],"unknown_field":1}],"something_new":true}"##;
        let state: PersistedState = serde_json::from_str(future).unwrap();
        assert_eq!(state.playlists[0].name, "F");

        // Empty playlist entry survives (no crash, no reset).
        let minimal = r#"{"playlists":[{}]}"#;
        let state: PersistedState = serde_json::from_str(minimal).unwrap();
        assert_eq!(state.playlists[0].name, "");
        assert!(state.playlists[0].track_keys.is_empty());
    }

    /// The test data-dir guard isolates persistence from the real
    /// %APPDATA%\Sonora: saving inside a guard must write to the temp dir
    /// only, and the guard removes it on drop.
    #[test]
    fn test_data_dir_guard_redirects_persistence() {
        // The sandbox override is process-wide (set by the FIRST guard and
        // never cleared), so state_path() always lands in a temp sandbox
        // once any test guard exists - including this one.
        let guard = TestDataDirGuard::new();
        let redirected = state_path();
        assert!(
            redirected.starts_with(std::env::temp_dir()),
            "state path must be sandboxed to a temp dir, got {redirected:?}"
        );
        if let Some(appdata) = std::env::var("APPDATA").ok().filter(|v| !v.is_empty()) {
            assert!(
                !redirected.starts_with(std::path::PathBuf::from(&appdata).join("Sonora")),
                "state path must never point at %APPDATA%/Sonora"
            );
        }
        // A save inside the guard lands in the temp dir, not APPDATA.
        save_state(&PersistedState::default());
        assert!(redirected.is_file(), "state written under temp dir");
        drop(guard);
    }
}
