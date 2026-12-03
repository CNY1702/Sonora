//! Music source configuration and folder scanning. Pure Rust only —
//! `walkdir` for traversal and `lofty` for tag/metadata reading; no external
//! binaries, WebView2, FFmpeg, or database servers.

use std::path::{Path, PathBuf};

use lofty::file::{AudioFile, TaggedFileExt};
use lofty::probe::read_from_path;
use lofty::tag::Accessor;
use walkdir::WalkDir;

use crate::library::Track;

#[derive(Clone)]
pub struct Source {
    /// Stable index used as the track `source_id`.
    pub id: usize,
    pub name: String,
    pub kind: SourceKind,
    /// Display path (e.g. `C:\Users\ianch\Music`); `(built-in)` for demo.
    pub path: String,
    /// Folder to rescan, `None` for the demo source.
    pub folder: Option<PathBuf>,
    pub track_count: u32,
}

#[derive(PartialEq, Clone)]
pub enum SourceKind {
    LocalFolder,
    Demo,
}

impl Source {
    pub fn kind_label(&self) -> &'static str {
        match self.kind {
            SourceKind::LocalFolder => "Local folder",
            SourceKind::Demo => "Demo content",
        }
    }
}

/// Demo source only; real folders are added by the user at runtime.
pub fn placeholder_sources() -> Vec<Source> {
    vec![Source {
        id: crate::library::DEMO_SOURCE_ID,
        name: "Demo Library".into(),
        kind: SourceKind::Demo,
        path: "(built-in)".into(),
        folder: None,
        track_count: 6,
    }]
}

const AUDIO_EXTENSIONS: [&str; 5] = ["mp3", "flac", "wav", "ogg", "m4a"];

fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| AUDIO_EXTENSIONS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

/// Scan a folder recursively for supported audio files, reading tags with
/// `lofty`; falls back to the file name when tags are missing. Returns the
/// discovered tracks (ids unassigned; the caller assigns them).
pub fn scan_folder(folder: &Path) -> Vec<Track> {
    let mut tracks = Vec::new();
    for entry in WalkDir::new(folder)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let path = entry.path();
        if !entry.file_type().is_file() || !is_audio_file(path) {
            continue;
        }
        if let Some(track) = read_track(path) {
            tracks.push(track);
        }
    }
    tracks
}

/// Read one audio file into a `Track`, tolerating missing/broken tags.
fn read_track(path: &Path) -> Option<Track> {
    let tagged = match read_from_path(path) {
        Ok(f) => f,
        Err(err) => {
            eprintln!("scan: skipping {}: {err}", path.display());
            return None;
        }
    };
    let duration_secs = tagged.properties().duration().as_secs() as u32;
    let (title, artist, album) = match tagged.primary_tag() {
        Some(tag) => (
            tag.title().map(|v| v.to_string()),
            tag.artist().map(|v| v.to_string()),
            tag.album().map(|v| v.to_string()),
        ),
        None => (None, None, None),
    };
    let fallback_title = Track::title_from_filename(path);
    Some(Track {
        id: 0,
        title: title.unwrap_or(fallback_title),
        artist: artist.unwrap_or_else(|| "Unknown Artist".into()),
        album: album.unwrap_or_else(|| "Local Files".into()),
        duration_secs,
        path: Some(path.to_path_buf()),
        source_id: 0, // assigned by the caller
    })
}
