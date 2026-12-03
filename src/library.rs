//! Library data model: tracks, playlists, and placeholder content.

#[derive(Clone)]
pub struct Track {
    pub id: u32,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_secs: u32,
}

impl Track {
    pub fn duration_label(&self) -> String {
        format!("{}:{:02}", self.duration_secs / 60, self.duration_secs % 60)
    }
}

#[derive(Clone)]
pub struct Playlist {
    pub name: String,
    pub track_ids: Vec<u32>,
}

pub struct Library {
    pub tracks: Vec<Track>,
    pub playlists: Vec<Playlist>,
}

impl Library {
    /// Placeholder library until real directory scanning lands.
    pub fn placeholder() -> Self {
        let tracks = vec![
            Track {
                id: 1,
                title: "Neon Corridor".into(),
                artist: "Static Bloom".into(),
                album: "Halogen".into(),
                duration_secs: 214,
            },
            Track {
                id: 2,
                title: "Paper Lanterns".into(),
                artist: "Marisol Vane".into(),
                album: "Evening Ferry".into(),
                duration_secs: 187,
            },
            Track {
                id: 3,
                title: "Low Tide Signal".into(),
                artist: "Cinder & Ash".into(),
                album: "Driftline".into(),
                duration_secs: 243,
            },
            Track {
                id: 4,
                title: "Glasshouse Waltz".into(),
                artist: "Odette Ferrand".into(),
                album: "Salon Recordings".into(),
                duration_secs: 176,
            },
            Track {
                id: 5,
                title: "Rust & Rainfall".into(),
                artist: "The Quiet Foundry".into(),
                album: "Workshop Tapes".into(),
                duration_secs: 258,
            },
            Track {
                id: 6,
                title: "Aurora Freight".into(),
                artist: "Static Bloom".into(),
                album: "Halogen".into(),
                duration_secs: 201,
            },
        ];
        let playlists = vec![
            Playlist {
                name: "Chill Mix".into(),
                track_ids: vec![2, 4, 3],
            },
            Playlist {
                name: "Focus Flow".into(),
                track_ids: vec![1, 6, 5],
            },
        ];
        Self { tracks, playlists }
    }

    pub fn track(&self, id: u32) -> Option<&Track> {
        self.tracks.iter().find(|t| t.id == id)
    }
}

#[derive(Clone)]
pub struct LyricLine {
    pub time_secs: u32,
    pub text: String,
}

/// Placeholder synced lyrics for the demo track.
pub fn placeholder_lyrics() -> Vec<LyricLine> {
    [
        (8, "City lights spill through the pane"),
        (14, "I count the streetcars going home"),
        (21, "Every window holds a story"),
        (28, "None of them are ours tonight"),
        (36, "So let the corridor glow"),
        (44, "We'll find our way by neon alone"),
    ]
    .into_iter()
    .map(|(time_secs, text)| LyricLine {
        time_secs,
        text: text.into(),
    })
    .collect()
}
