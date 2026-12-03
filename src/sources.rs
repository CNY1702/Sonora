//! Music source configuration. Placeholder sources stand in for future
//! local-directory scanning and other pure-Rust backends. No external
//! binaries, WebView2, FFmpeg, or database servers are used.

#[derive(Clone)]
pub struct Source {
    pub name: String,
    pub kind: SourceKind,
    pub path: String,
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

pub fn placeholder_sources() -> Vec<Source> {
    vec![
        Source {
            name: "Demo Library".into(),
            kind: SourceKind::Demo,
            path: "(built-in)".into(),
            track_count: 6,
        },
        Source {
            name: "Music".into(),
            kind: SourceKind::LocalFolder,
            path: "C:\\Users\\ianch\\Music".into(),
            track_count: 0,
        },
    ]
}
