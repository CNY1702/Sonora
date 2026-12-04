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

/// Sanitize tag text for egui rendering: replace fullwidth pipes and other
/// fullwidth forms with ASCII, strip emojis / pictographs / control glyphs
/// (the boxes `□` egui shows for missing glyphs), and collapse whitespace.
pub fn sanitize_tag_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        let c = match c {
            '｜' => '|',   // fullwidth vertical line
            '＿' => '_',
            '：' => ':',
            '　' => ' ',   // ideographic space
            // Fullwidth ASCII forms ＼ ＾ ｀ ａ-ｚ Ａ-Ｚ ０-９ map to ASCII.
            c if ('\u{FF01}'..='\u{FF5E}').contains(&c) => {
                char::from_u32(c as u32 - 0xFEE0).unwrap_or(c)
            }
            c => c,
        };
        // Drop emojis/pictographs/symbols egui's default font can't render,
        // plus control characters (they show as □ tofu boxes).
        let is_symbol_or_emoji = matches!(c,
            '\u{1F000}'..='\u{1FAFF}'   // pictographs, emojis, game symbols
            | '\u{2600}'..='\u{27BF}'   // misc symbols & dingbats
            | '\u{FE00}'..='\u{FE0F}'   // variation selectors
            | '\u{200D}'                // ZWJ
            | '\u{2190}'..='\u{21FF}'   // arrows
            | '\u{2B00}'..='\u{2BFF}'   // misc symbols & arrows
            | '\u{E000}'..='\u{F8FF}'   // private use area
        );
        let is_control = c.is_control();
        if !is_symbol_or_emoji && !is_control {
            out.push(c);
        }
    }
    // Collapse runs of whitespace left by stripped symbols.
    out.split_whitespace().collect::<Vec<&str>>().join(" ")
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
    let mut title = sanitize_tag_text(&title.unwrap_or(fallback_title));
    let mut artist = sanitize_tag_text(&artist.unwrap_or_else(|| "Unknown Artist".into()));
    // No embedded tags (or a " - Topic" auto-channel): split the "Artist -
    // Title" form from the title, and clean " - Topic" suffixes so saved
    // YouTube tracks show their real artist instead of "Unknown Artist".
    artist = artist.trim_end_matches(" - Topic").to_owned();
    if (artist == "Unknown Artist" || artist.is_empty()) && title.contains(" - ") {
        if let Some((embedded_artist, song)) = crate::lyrics::split_artist_song_public(&title) {
            artist = embedded_artist;
            title = song;
        }
    }
    Some(Track {
        id: 0,
        title,
        artist,
        album: sanitize_tag_text(&album.unwrap_or_else(|| "Local Files".into())),
        duration_secs,
        path: Some(path.to_path_buf()),
        source_id: 0, // assigned by the caller
    })
}
