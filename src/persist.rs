//! App-state persistence: everything worth keeping across restarts (added
//! folders, custom playlists, liked tracks, volume/mute, cached online
//! lyrics) serialized to `%APPDATA%\rustify-player\state.json`, falling back
//! to `./rustify_state.json` when `APPDATA` is unavailable.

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
    /// Global UI text scale (1.0 = default; 0.80..=1.50).
    #[serde(default = "default_ui_scale")]
    pub ui_scale: f32,
    /// Offline lyrics cache from LRCLIB fetches.
    #[serde(default)]
    pub lyrics: Vec<CachedLyrics>,
}

fn default_ui_scale() -> f32 {
    1.0
}

fn default_volume() -> f32 {
    0.8
}

/// Preferred state file location, or the portable fallback path.
pub fn state_path() -> std::path::PathBuf {
    match std::env::var("APPDATA") {
        Ok(appdata) if !appdata.is_empty() => {
            std::path::PathBuf::from(appdata)
                .join("rustify-player")
                .join("state.json")
        }
        _ => std::path::PathBuf::from("./rustify_state.json"),
    }
}

/// Load persisted state; `None` when no readable state file exists yet, so
/// the caller keeps its built-in demo content on first launch.
pub fn load_state() -> Option<PersistedState> {
    let path = state_path();
    let text = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Write the state atomically-ish; failures are logged, never fatal.
pub fn save_state(state: &PersistedState) {
    let path = state_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    match serde_json::to_string_pretty(state) {
        Ok(json) => {
            if let Err(err) = std::fs::write(&path, json) {
                eprintln!("persist: cannot write {}: {err}", path.display());
            }
        }
        Err(err) => eprintln!("persist: cannot serialize state: {err}"),
    }
}
