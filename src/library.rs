//! Library data model: tracks, playlists, and placeholder content.

use std::path::PathBuf;

#[derive(Clone)]
pub struct Track {
    pub id: u32,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_secs: u32,
    /// Absolute path to the audio file; `None` for built-in demo tracks.
    pub path: Option<PathBuf>,
    /// Id of the source this track belongs to (used for source removal).
    pub source_id: usize,
}

impl Track {
    pub fn duration_label(&self) -> String {
        format!("{}:{:02}", self.duration_secs / 60, self.duration_secs % 60)
    }

    /// Human-readable fallback title from a file name ("my_song.mp3" -> "My Song").
    pub fn title_from_filename(path: &std::path::Path) -> String {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Unknown Track")
            .replace(['_', '-'], " ")
    }

    /// The permanent identity of a track for playlist membership: the
    /// normalized lowercase file path for local files, or `demo:<title>` for
    /// built-in demo tracks. Immune to rescans — ids may be recomputed, but
    /// this key never changes.
    pub fn stable_key(&self) -> String {
        match &self.path {
            Some(p) => p.to_string_lossy().to_lowercase(),
            None => format!("demo:{}", self.title.to_lowercase()),
        }
    }

    /// Deterministic, stable numeric id hashed from the same normalized key,
    /// used for egui widget ids and current-track tracking. Rescans never
    /// change it.
    pub fn stable_id(path: Option<&std::path::Path>, demo_title: &str) -> u32 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        match path {
            Some(p) => {
                p.to_string_lossy().to_lowercase().hash(&mut hasher);
            }
            None => {
                "demo".hash(&mut hasher);
                demo_title.hash(&mut hasher);
            }
        }
        (hasher.finish() & 0x7FFF_FFFF) as u32
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Playlist {
    /// Defaults to empty so a truncated/malformed entry in an older JSON
    /// format degrades to a harmless empty playlist instead of failing the
    /// whole state load and resetting every playlist to default.
    #[serde(default)]
    pub name: String,
    /// Accent color used for the sidebar/card badge, stored as `#RRGGBB`.
    #[serde(default = "default_playlist_color")]
    pub color: String,
    /// Tracks are referenced by `Track::stable_key()` — the normalized file
    /// path (or `demo:<title>`) — which survives folder rescans and id
    /// recomputation. NEVER cleared or rewritten during rescans.
    /// Defaults to empty so an older JSON format without this field (or a
    /// truncated entry) migrates cleanly instead of failing the whole
    /// state load and resetting everything to default.
    #[serde(default)]
    pub track_keys: Vec<String>,
}

fn default_playlist_color() -> String {
    "#1DB954".to_owned()
}

impl Playlist {
    /// Resolve the playlist's track list against the current library, in
    /// playlist order. Keys whose tracks were genuinely deleted from disk
    /// resolve to nothing and are skipped for playback.
    ///
    /// (Playback goes through `resolve_full` + app-side queue building, so
    /// online tracks are handled too; this local-only variant is retained
    /// for potential external uses.)
    #[allow(dead_code)]
    pub fn resolve<'a>(&self, library: &'a Library) -> Vec<&'a Track> {
        self.track_keys
            .iter()
            .filter_map(|key| library.track_by_key(key))
            .collect()
    }

    /// Resolve playlist keys to `Track`s, including online tracks
    /// ("yt:<id>") which materialize as pseudo-Track entries with a
    /// negative id — used by the Playlists view so newly added online
    /// tracks render immediately.
    pub fn resolve_full(
        &self,
        library: &Library,
        online_tracks: &std::collections::HashMap<String, crate::youtube::OnlineTrack>,
    ) -> Vec<(String, Track)> {
        self.track_keys
            .iter()
            .filter_map(|key| {
                if let Some(t) = library.track_by_key(key) {
                    Some((key.clone(), t.clone()))
                } else if let Some(online) = online_tracks.get(key) {
                    Some((
                        key.clone(),
                        Track {
                            // u32::MAX: cannot collide with local ids.
                            id: u32::MAX,
                            title: online.title.clone(),
                            artist: online.channel.clone(),
                            album: "YouTube".to_owned(),
                            duration_secs: online.duration_secs,
                            path: None,
                            source_id: 0,
                        },
                    ))
                } else {
                    None
                }
            })
            .collect()
    }

    /// True when the playlist contains this track key.
    pub fn contains_key(&self, key: &str) -> bool {
        self.track_keys.iter().any(|k| k == key)
    }

    /// Remove one track key (one occurrence) from the playlist.
    pub fn remove_key(&mut self, key: &str) {
        if let Some(pos) = self.track_keys.iter().position(|k| k == key) {
            self.track_keys.remove(pos);
        }
    }

    /// Append a track key if not already present (no duplicates).
    pub fn push_key(&mut self, key: String) {
        if !self.contains_key(&key) {
            self.track_keys.push(key);
        }
    }
}

pub struct Library {
    pub tracks: Vec<Track>,
    pub playlists: Vec<Playlist>,
}

impl Library {
    /// Empty starting library: real tracks come from scanned user folders.
    pub fn placeholder() -> Self {
        Self {
            tracks: Vec::new(),
            playlists: Vec::new(),
        }
    }

    pub fn track(&self, id: u32) -> Option<&Track> {
        self.tracks.iter().find(|t| t.id == id)
    }

    /// Look up a track by its stable key.
    pub fn track_by_key(&self, key: &str) -> Option<&Track> {
        self.tracks.iter().find(|t| t.stable_key() == key)
    }

    /// Append scanned tracks.
    pub fn extend_tracks(&mut self, mut new_tracks: Vec<Track>) {
        self.tracks.append(&mut new_tracks);
    }

    /// Remove a single track from the library. Its key intentionally stays
    /// in playlists so re-adding the file restores membership — playback
    /// skips unresolvable keys.
    pub fn remove_track(&mut self, id: u32) {
        self.tracks.retain(|t| t.id != id);
    }

    /// Remove every track belonging to a source. Playlist `track_keys` are
    /// intentionally untouched: re-adding the folder restores membership.
    pub fn remove_source_tracks(&mut self, source_id: usize) {
        self.tracks.retain(|t| t.source_id != source_id);
    }

    /// Replace a source's tracks with a fresh scan result. Ids are
    /// recomputed deterministically from the same stable keys, and playlist
    /// keys are never touched — membership is permanent.
    pub fn replace_source_tracks(&mut self, source_id: usize, fresh: Vec<Track>) {
        let mut new_tracks = fresh;
        for track in &mut new_tracks {
            track.id = Track::stable_id(track.path.as_deref(), &track.title);
            track.source_id = source_id;
        }
        self.remove_source_tracks(source_id);
        self.tracks.extend(new_tracks);
    }
}
