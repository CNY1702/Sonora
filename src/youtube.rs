//! YouTube search & streaming via an external `yt-dlp.exe` binary, driven
//! with plain `std::process::Command` (no extra crates). yt-dlp itself is
//! not bundled: the app looks for it next to the executable, in the working
//! directory, or on `PATH`, and online features degrade gracefully when it
//! is missing.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};

/// One search hit from `ytsearch8:` — enough metadata to display, stream,
/// and query LRCLIB for synced lyrics.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OnlineTrack {
    pub id: String,
    pub title: String,
    /// Display artist (Topic suffix stripped, structured artists preferred).
    pub channel: String,
    /// Original channel name before stripping (used for the "official
    /// audio" sort priority).
    pub raw_channel: String,
    pub duration_secs: u32,
    /// Album/song thumbnail URL (largest entry of the row's thumbnail
    /// list); `None` falls back to the `i.ytimg.com/vi/<id>/mqdefault.jpg`
    /// convention at load time.
    pub thumbnail_url: Option<String>,
}

/// Where yt-dlp was found, for status display.
#[derive(Clone, Debug)]
pub enum YtDlpSource {
    NextToExe,
    WorkingDir,
    ManifestDir,
    Path,
}

impl YtDlpSource {
    pub fn label(&self) -> &'static str {
        match self {
            YtDlpSource::NextToExe => "next to executable",
            YtDlpSource::WorkingDir => "working directory",
            YtDlpSource::ManifestDir => "project directory",
            YtDlpSource::Path => "system PATH",
        }
    }
}

/// Canonicalize a candidate into an absolute `PathBuf`, stripping the
/// Windows `\\?\` extended-length prefix so downstream tools and logs see a
/// plain path. `Command::new` needs this absolute form — a bare relative
/// string resolves against whatever the process's CWD happens to be.
fn resolve_absolute(path: PathBuf) -> PathBuf {
    match std::fs::canonicalize(&path) {
        Ok(canonical) => {
            let text = canonical.to_string_lossy();
            let stripped = text.trim_start_matches(r"\\?\").to_owned();
            PathBuf::from(stripped)
        }
        // Canonicalize can fail on some network/UNC setups; an absolute
        // input is still fine as-is, a relative one is made absolute
        // against the CWD.
        Err(_) => {
            if path.is_absolute() {
                path
            } else {
                match std::env::current_dir() {
                    Ok(cwd) => cwd.join(&path),
                    Err(_) => path,
                }
            }
        }
    }
}

/// Resolve `yt-dlp.exe` to an absolute path: (a) next to the running
/// executable, (b) the current working directory, (c) the project/manifest
/// directory (dev runs), (d) first match on `PATH`.
pub fn locate_ytdlp() -> Option<(CommandTemplate, YtDlpSource)> {
    // (a) Next to the running .exe (deployed installs).
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("yt-dlp.exe");
            if candidate.is_file() {
                return Some((
                    CommandTemplate::Path(resolve_absolute(candidate)),
                    YtDlpSource::NextToExe,
                ));
            }
        }
    }
    // (b) Current working directory (typical `cargo run` from the repo root).
    if let Ok(cwd) = std::env::current_dir() {
        let candidate = cwd.join("yt-dlp.exe");
        if candidate.is_file() {
            return Some((
                CommandTemplate::Path(resolve_absolute(candidate)),
                YtDlpSource::WorkingDir,
            ));
        }
    }
    // (c) Project directory (the dev profile binary lives in target/, but
    // the binary is invoked from the manifest dir's context).
    let manifest_candidate = Path::new(env!("CARGO_MANIFEST_DIR")).join("yt-dlp.exe");
    if manifest_candidate.is_file() {
        return Some((
            CommandTemplate::Path(resolve_absolute(manifest_candidate)),
            YtDlpSource::ManifestDir,
        ));
    }
    // (d) Scan PATH directories explicitly so we hold a concrete absolute
    // path rather than relying on the loader's implicit search.
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("yt-dlp.exe");
            if candidate.is_file() {
                return Some((
                    CommandTemplate::Path(resolve_absolute(candidate)),
                    YtDlpSource::Path,
                ));
            }
        }
    }
    None
}

/// A prepared `Command` factory: every yt-dlp invocation starts from this
/// and gets `CREATE_NO_WINDOW` applied so no console flashes on Windows.
#[derive(Clone, Debug)]
pub enum CommandTemplate {
    /// Explicit path to `yt-dlp.exe`.
    Path(PathBuf),
}

impl CommandTemplate {
    pub fn command(&self) -> Command {
        let mut cmd = match self {
            CommandTemplate::Path(path) => Command::new(path),
        };
        // yt-dlp is a Python program: on Windows its stdout defaults to the
        // legacy console code page (e.g. cp950/cp1252), so non-ASCII titles
        // come through the pipe mangled. Force UTF-8 both via env vars and
        // the `--encoding` flag so `%(title)s` / `%(channel)s` keep CJK
        // characters intact.
        cmd.env("PYTHONUTF8", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .arg("--encoding")
            .arg("utf-8");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        cmd
    }
}

/// Extract the true artist from a YouTube Music / YouTube entry, in order:
/// 1. `artists` (non-empty array of strings, joined with ", "),
/// 2. `artist` (non-empty string),
/// 3. `channel` / `uploader` with " - Topic" stripped.
fn extract_artist(value: &serde_json::Value) -> Option<String> {
    // 1/2. `artists` / `creators` arrays: entries may be plain strings or
    // {"name": "..."} objects (YouTube Music uses the object form).
    for key in ["artists", "creators"] {
        if let Some(list) = value.get(key).and_then(|v| v.as_array()) {
            let names: Vec<String> = list
                .iter()
                .filter_map(|a| {
                    a.as_str().map(str::to_owned).or_else(|| {
                        a.get("name")
                            .and_then(|n| n.as_str())
                            .map(str::to_owned)
                    })
                })
                .filter(|n| !n.trim().is_empty())
                .collect();
            if !names.is_empty() {
                return Some(names.join(", "));
            }
        }
    }
    // 3. Plain artist string (skipping flat-row "NA" placeholders).
    if let Some(artist) = value.get("artist").and_then(|v| v.as_str()) {
        if !is_missing_artist(artist) {
            return Some(artist.to_owned());
        }
    }
    // 4. Channel/uploader, stripping the auto-generated " - Topic" suffix.
    // `strip_suffix` removes exactly one occurrence from the end — never
    // characters from the middle of the name. "NA" rows are skipped so a
    // missing uploader doesn't shadow a real channel value.
    for key in ["uploader", "channel"] {
        if let Some(name) = value.get(key).and_then(|v| v.as_str()) {
            if !is_missing_artist(name) {
                let trimmed = name.strip_suffix(" - Topic").unwrap_or(name);
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// Values that mean "no real artist was printed for this row".
fn is_missing_artist(artist: &str) -> bool {
    let a = artist.trim();
    a.is_empty() || a == "NA" || a == "Unknown Artist" || a == "Unknown artist"
}

/// Clean an artist display string: strip a trailing " - Topic" once and
/// drop duplicate consecutive names from comma-joined lists ("A, A" -> "A").
fn clean_artist_display(artist: &str) -> String {
    let trimmed = artist.strip_suffix(" - Topic").unwrap_or(artist).trim();
    // Split comma-separated parts, dropping case-insensitive duplicates.
    let mut seen: Vec<String> = Vec::new();
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let lower = part.to_lowercase();
        if !seen.iter().any(|s| s == &lower) {
            seen.push(lower.clone());
        }
    }
    // Rebuild preserving the original casing of the first occurrences.
    let mut out = Vec::new();
    for wanted in &seen {
        if let Some(orig) = trimmed
            .split(',')
            .map(str::trim)
            .find(|p| p.to_lowercase() == *wanted)
        {
            out.push(orig.to_owned());
        }
    }
    if out.is_empty() {
        trimmed.to_owned()
    } else {
        out.join(", ")
    }
}

/// Derive the artist for a flat row: the extracted value (if real), else
/// the left side of an "Artist - Song" split embedded in the title.
fn resolve_artist(value: &serde_json::Value, title: &str) -> Option<String> {
    if let Some(artist) = extract_artist(value) {
        let cleaned = clean_artist_display(&artist);
        if !is_missing_artist(&cleaned) {
            return Some(cleaned);
        }
    }
    // Fallback: YouTube Music flat rows often print "Song - Artist" or
    // "Artist - Song" titles when no artist field survives; the left side
    // of a spaced dash is the best available name.
    if let Some((left, _right)) = split_title_artist(title) {
        let cleaned = clean_artist_display(&left);
        if !is_missing_artist(&cleaned) {
            return Some(cleaned);
        }
    }
    None
}

/// Split a title on its first spaced dash (" - "): returns (left, right).
/// Only the spaced form — bare hyphens are usually part of the song name.
fn split_title_artist(title: &str) -> Option<(String, String)> {
    let pos = title.find(" - ")?;
    let left = title[..pos].trim();
    let right = title[pos + 3..].trim();
    if left.is_empty() || right.is_empty() {
        return None;
    }
    Some((left.to_owned(), right.to_owned()))
}

/// Parse a duration from either a numeric `duration` (seconds) or a
/// `"MM:SS"` / `"HH:MM:SS"` `duration_string` (YouTube Music often leaves
/// `duration` null).
fn extract_duration(value: &serde_json::Value) -> u32 {
    if let Some(secs) = value.get("duration").and_then(|v| v.as_f64()) {
        if secs.is_finite() && secs > 0.0 {
            return secs as u32;
        }
    }
    let Some(text) = value.get("duration_string").and_then(|v| v.as_str()) else {
        return 0;
    };
    let mut total = 0u64;
    for part in text.trim().split(':') {
        let n: u64 = part.parse().unwrap_or(0);
        total = total * 60 + n;
    }
    total as u32
}

/// Parse `--dump-json --flat-playlist` output: one JSON object per line.
pub fn parse_search_lines(text: &str) -> Vec<OnlineTrack> {
    let mut tracks = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || !line.starts_with('{') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let id = value
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();
        // Flat `--print` rows emit "NA" for missing fields, and playlist
        // rows can reference non-video entries: only real 11-character
        // video ids are playable/streamable, so skip everything else.
        if id == "NA" || id.len() != 11 {
            continue;
        }
        let title = value
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown title")
            .to_owned();
        let raw_channel = value
            .get("channel")
            .or_else(|| value.get("uploader"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        // Real artist or title-derived fallback; "Unknown artist" only when
        // neither the row fields nor the title carry a usable name.
        let channel = resolve_artist(&value, &title).unwrap_or_else(|| "Unknown artist".to_owned());
        let duration_secs = extract_duration(&value);
        tracks.push(OnlineTrack {
            id,
            title,
            channel,
            raw_channel,
            duration_secs,
            thumbnail_url: None,
        });
    }
    tracks
}

/// Run `yt-dlp --dump-json --flat-playlist ytsearch8:<query>` and parse the
/// result lines. Runs on a background thread only (blocking subprocess I/O).
/// Title markers that identify official music *videos* / lyric videos
/// rather than plain audio tracks. Filtered out of search results (unless
/// the user explicitly searched for "video" or "lyrics").
const VIDEO_TITLE_MARKERS: [&str; 8] = [
    "(official video)",
    "(official music video)",
    "(official hd video)",
    "(official 4k video)",
    "[official video]",
    "(lyrics)",
    "(lyric video)",
    "[lyrics]",
];

/// Extra markers for the plain-YouTube fallback (`ytsearch8:`): non-song
/// content that a music query tends to surface — dance/clip/fight uploads,
/// choreography, rehearsals, 10-hour loops, reaction videos.
const NON_SONG_MARKERS: [&str; 12] = [
    "dance rehearsal",
    "choreography",
    "clip (",
    "fight - ",
    "reaction",
    "cover by",
    "live action music video",
    "10 hour",
    "1 hour",
    "screensaver",
    "wallpaper",
    "stimulation",
];

/// True when the user's own query explicitly asks for videos/lyrics, in
/// which case the video-marker filter above must not apply.
fn query_wants_videos(query: &str) -> bool {
    let q = query.to_lowercase();
    q.contains("video") || q.contains("lyrics") || q.contains("lyric")
}

/// True when a result title carries one of the video/lyrics markers.
fn is_video_result(title: &str) -> bool {
    let lower = title.to_lowercase();
    VIDEO_TITLE_MARKERS.iter().any(|m| lower.contains(m))
}

/// True when a plain-YouTube result is clearly not a song (clips, dances,
/// ambient loops, reactions). Only applied to `ytsearch8:` fallback rows —
/// YouTube Music rows are songs by construction.
fn is_non_song_result(title: &str) -> bool {
    let lower = title.to_lowercase();
    NON_SONG_MARKERS.iter().any(|m| lower.contains(m))
}

/// Post-process raw flat-playlist lines into displayable tracks: strip
/// " - Topic" from channel names, drop official video / lyric video results
/// (unless the query asked for them), optionally drop non-song YouTube
/// uploads, prioritize official audio channels, and cap the list. Returns
/// an empty vec when nothing survived.
fn finish_search_ex(text: &str, query: &str, plain_youtube: bool) -> Vec<OnlineTrack> {
    let mut tracks = parse_search_lines(text);
    // Songs only: drop official video / lyric video results unless the
    // user explicitly typed "video" or "lyrics".
    if !query_wants_videos(query) {
        tracks.retain(|t| !is_video_result(&t.title));
    }
    if plain_youtube {
        tracks.retain(|t| !is_non_song_result(&t.title));
    }
    // Prefer " - Topic" (official audio) channels first, keeping relative
    // order inside each group — a stable sort by "is official".
    tracks.sort_by_key(|t| {
        let official = t.raw_channel.to_lowercase().ends_with(" - topic");
        !official as u8
    });
    tracks.truncate(12);
    tracks
}

/// Run one yt-dlp flat-playlist search command and collect stdout. Returns
/// `None` when yt-dlp itself fails (its stderr's first line is the reason).
fn run_flat_search(cmd: &CommandTemplate, args: &[&str]) -> Result<String, String> {
    let mut command = cmd.command();
    for arg in common_ytdlp_args() {
        command.arg(arg);
    }
    for arg in args {
        command.arg(arg);
    }
    let output = command
        .output()
        .map_err(|e| format!("cannot run yt-dlp: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let first_line = stderr.lines().next().unwrap_or("unknown yt-dlp error");
        return Err(first_line.to_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Query YouTube Music's InnerTube search endpoint for the *Songs* filter
/// directly over HTTPS (`ureq`, POST `youtubei/v1/search`). This returns
/// the exact official studio-song list the Music app shows — real artist
/// names, durations, video ids — in a few hundred milliseconds, with no
/// yt-dlp process at all. Blocks; call from a background thread.
/// Result of an InnerTube Songs search: the page's tracks plus the
/// continuation token for the next page (None = no more pages).
pub type SongSearchPage = (Vec<OnlineTrack>, Option<String>);

/// URL-encoded Songs-filter params (returns a full 20-track shelf WITH a
/// pagination continuation token). The literal-encoded variant some client
/// versions expect is tried second; a params-less general search is the
/// last resort.
const PARAMS_SONGS_ENCODED: &str = "EgWKAQIIAWoKEAMQBBAJEAoQBQ%3D%3D";
const PARAMS_SONGS_LITERAL: &str = "EgWKAQIIAWoKEAMQBBAJEAoQBQ==";

fn innertube_post(url: &str, body: serde_json::Value) -> Result<serde_json::Value, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .timeout_global(Some(std::time::Duration::from_secs(8)))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64)")
        .build()
        .into();
    let mut response = agent
        .post(url)
        .header("Content-Type", "application/json")
        .send_json(body)
        .map_err(|e| format!("InnerTube request failed: {e}"))?;
    response
        .body_mut()
        .read_json()
        .map_err(|e| format!("InnerTube parse failed: {e}"))
}

fn innertube_client_context() -> serde_json::Value {
    serde_json::json!({
        "client": {
            "clientName": "WEB_REMIX",
            "clientVersion": "1.20241127.01.00",
            "hl": "en",
            "gl": "MY",
        }
    })
}

pub fn innertube_song_search(query: &str) -> Result<SongSearchPage, String> {
    const ENDPOINT: &str = "https://music.youtube.com/youtubei/v1/search?prettyPrint=false";
    // Try the URL-encoded Songs filter first (full 20-track shelf with a
    // continuation token); fall back to the literal form, then to a
    // params-less general search if a variant returns zero tracks.
    let attempts = [
        Some(PARAMS_SONGS_ENCODED),
        Some(PARAMS_SONGS_LITERAL),
        None,
    ];
    let mut last_err = String::from("no search variant succeeded");
    for params in attempts {
        let mut body = serde_json::json!({
            "context": innertube_client_context(),
            "query": query,
        });
        if let Some(p) = params {
            body["params"] = serde_json::json!(p);
        }
        match innertube_post(ENDPOINT, body) {
            Ok(value) => {
                let (tracks, continuation) = parse_innertube_songs(&value);
                if !tracks.is_empty() {
                    return Ok((tracks, continuation));
                }
                last_err = "search returned 0 tracks".to_owned();
            }
            Err(e) => {
                last_err = e;
            }
        }
    }
    Err(last_err)
}

/// Extract the next-page continuation token from a search response: both
/// `musicShelfRenderer.continuations[0].nextContinuationData.continuation`
/// and a trailing `continuationItemRenderer` row in `contents`.
fn extract_continuation(value: &serde_json::Value, shelf_pointer: &str) -> Option<String> {
    // Path 1: shelf continuations array.
    if let Some(token) = value
        .pointer(&format!("{shelf_pointer}/continuations/0/nextContinuationData/continuation"))
        .and_then(|v| v.as_str())
    {
        return Some(token.to_owned());
    }
    // Path 2: last item of contents is a continuationItemRenderer.
    if let Some(items) = value.pointer(&format!("{shelf_pointer}/contents")).and_then(|v| v.as_array()) {
        if let Some(last) = items.last() {
            if let Some(token) = last
                .pointer("/continuationItemRenderer/continuationEndpoint/continuationCommand/token")
                .and_then(|v| v.as_str())
            {
                return Some(token.to_owned());
            }
        }
    }
    None
}

/// Fetch the next page of an InnerTube Songs search using a continuation
/// token. Same WEB_REMIX client context; tracks parse from
/// `continuationContents.musicShelfContinuation.contents`, the next token
/// from its `continuations`.
pub fn fetch_search_continuation(continuation: &str) -> Result<SongSearchPage, String> {
    const ENDPOINT_TEMPLATE: &str =
        "https://music.youtube.com/youtubei/v1/search?ctoken={ctoken}&continuation={ctoken}&type=next&prettyPrint=false";
    let url = ENDPOINT_TEMPLATE.replace("{ctoken}", continuation);
    let body = serde_json::json!({
        "context": innertube_client_context(),
        "continuation": continuation,
    });
    let value = innertube_post(&url, body)?;
    // Tracks: continuationContents.musicShelfContinuation.contents first,
    // falling back to onResponseReceivedCommands.appendContinuationItemsAction.
    let mut tracks = Vec::new();
    if let Some(rows) = value
        .pointer("/continuationContents/musicShelfContinuation/contents")
        .and_then(|v| v.as_array())
    {
        for item in rows {
            if let Some(row) = item.get("musicResponsiveListItemRenderer") {
                if let Some(t) = parse_row_into_track(row) {
                    tracks.push(t);
                }
            }
        }
    }
    if tracks.is_empty() {
        if let Some(items) = value
            .pointer("/onResponseReceivedCommands/0/appendContinuationItemsAction/continuationItems")
            .and_then(|v| v.as_array())
        {
            for item in items {
                if let Some(row) = item.get("musicResponsiveListItemRenderer") {
                    if let Some(t) = parse_row_into_track(row) {
                        tracks.push(t);
                    }
                }
            }
        }
    }
    // Next token: same two paths as the initial search.
    let next = extract_continuation(&value, "/continuationContents/musicShelfContinuation")
        .or_else(|| {
            let items = value
                .pointer("/onResponseReceivedCommands/0/appendContinuationItemsAction/continuationItems")
                .and_then(|v| v.as_array())?;
            let last = items.last()?;
            last.pointer("/continuationItemRenderer/continuationEndpoint/continuationCommand/token")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        });
    Ok((tracks, next))
}

/// Extract one track from a `musicResponsiveListItemRenderer` row.
fn parse_row_into_track(row: &serde_json::Value) -> Option<OnlineTrack> {
    let video_id = row
        .pointer("/playlistItemData/videoId")
        .and_then(|v| v.as_str())
        .or_else(|| {
            row.pointer(
                "/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/videoId",
            )
            .and_then(|v| v.as_str())
        })?
        .to_owned();
    if video_id.len() != 11 {
        return None;
    }
    let title = row
        .pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/text")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown title")
        .to_owned();
    let runs: Vec<&str> = row
        .pointer("/flexColumns/1/musicResponsiveListItemFlexColumnRenderer/text/runs")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|r| r.get("text").and_then(|t| t.as_str()))
                .collect()
        })
        .unwrap_or_default();
    let artist = runs
        .first()
        .filter(|t| !t.trim().is_empty())
        .map(|t| clean_topic_artist(t))
        .unwrap_or_else(|| "Unknown artist".to_owned());
    let duration_secs = runs.iter().rev().find_map(|t| parse_mmss(t)).unwrap_or(0);
    let thumbnail_url = row
        .pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
        .and_then(|v| v.as_array())
        .and_then(|list| list.last())
        .and_then(|t| t.get("url"))
        .and_then(|u| u.as_str())
        .map(str::to_owned);
    Some(OnlineTrack {
        id: video_id,
        title,
        channel: artist.clone(),
        raw_channel: artist,
        duration_secs,
        thumbnail_url,
    })
}

/// Walk the InnerTube Songs response: every `musicShelfRenderer` holds
/// `musicResponsiveListItemRenderer` rows with playlistItemData.videoId,
/// a title run, and a second column "Artist • Album • mm:ss".
/// Page result: tracks + next-page continuation token.
fn parse_innertube_songs(value: &serde_json::Value) -> (Vec<OnlineTrack>, Option<String>) {
    let mut tracks = Vec::new();
    let Some(contents) = value
        .pointer("/contents/tabbedSearchResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents")
        .and_then(|v| v.as_array())
    else {
        return (tracks, None);
    };
    for section in contents {
        let Some(items) = section
            .get("musicShelfRenderer")
            .and_then(|s| s.get("contents"))
            .and_then(|v| v.as_array())
        else {
            continue;
        };
        for item in items {
            let Some(row) = item.get("musicResponsiveListItemRenderer") else {
                continue;
            };
            if let Some(track) = parse_row_into_track(row) {
                tracks.push(track);
            }
        }
    }
    // Continuation token for the next page of the Songs shelf.
    let continuation = value
        .pointer("/contents/tabbedSearchResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicShelfRenderer/continuations/0/nextContinuationData/continuation")
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    (tracks, continuation)
}

pub enum DownloadOutcome {
    /// Saved successfully.
    Saved,
    Failed(String),
}

/// Resolve a video's real artist/title via `--dump-json --no-download`
/// (one quick metadata query) — used before saving when the search result
/// lacked artist info so the file lands as "<Artist> - <Title>.<ext>".
pub fn resolve_metadata(cmd: &CommandTemplate, video_id: &str) -> Result<(String, String), String> {
    let url = format!("https://www.youtube.com/watch?v={video_id}");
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
        let first_line = stderr.lines().next().unwrap_or("unknown yt-dlp error");
        return Err(first_line.to_owned());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value = serde_json::from_str(stdout.trim())
        .map_err(|e| format!("metadata parse failed: {e}"))?;
    let artist = extract_artist(&value).unwrap_or_else(|| "Unknown Artist".to_owned());
    let title = value
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown Title")
        .to_owned();
    Ok((artist, title))
}

/// Download a video's native audio into `folder` as
/// "<Artist> - <Title>.<ext>" (local scanning then splits the artist and
/// title automatically). No `-x`/`--audio-format` transcoding — that needs
/// ffmpeg; the native bestaudio (m4a/webm) is saved as-is and plays fine
/// via symphonia.
/// One entry of a batch playlist download: either a local file to copy, or
/// an online (YouTube) track to fetch via yt-dlp.
pub enum PlaylistDownloadItem {
    /// Copy this file into the target folder (name: `Artist - Title.ext`).
    Local {
        path: std::path::PathBuf,
        base_name: String,
    },
    /// yt-dlp download into the target folder.
    Online { video_id: String, base_name: String },
}

/// Outcome of one playlist-download entry.
pub enum PlaylistDownloadOutcome {
    Done,
    Skipped,
    Failed(String),
}

/// Build the OS-safe `"Artist - Title"` base filename for a track: strips
/// invalid Windows characters (`\ / : * ? " < > |`), avoids duplicating the
/// artist when the title already starts with it, and falls back to the bare
/// title when the artist is unknown/empty.
pub fn playlist_track_base_name(artist: &str, title: &str) -> String {
    let artist_known = !artist.trim().is_empty() && artist != "Unknown artist";
    let title_starts_with_artist =
        artist_known && title.to_lowercase().starts_with(&artist.to_lowercase());
    if !artist_known || title_starts_with_artist {
        sanitize_filename_part(title)
    } else {
        format!(
            "{} - {}",
            sanitize_filename_part(artist),
            sanitize_filename_part(title)
        )
    }
}

/// Run the whole playlist download: `worker_count` concurrent worker threads
/// pull job indices from a shared `AtomicUsize` cursor, sending each entry's
/// outcome through `tx` as it completes. Returns when every job is done (or
/// `cancel` flips). Channels keep the UI non-blocking; each message is
/// `(job index, outcome)`.
pub fn download_playlist_batch(
    cmd: &CommandTemplate,
    jobs: Vec<PlaylistDownloadItem>,
    folder: std::path::PathBuf,
    cancel: std::sync::Arc<AtomicBool>,
    tx: std::sync::mpsc::Sender<(usize, PlaylistDownloadOutcome)>,
) {
    const WORKER_COUNT: usize = 3;
    let cursor = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let jobs = std::sync::Arc::new(jobs);
    let folder = std::sync::Arc::new(folder);
    let mut handles = Vec::new();
    for _ in 0..WORKER_COUNT.min(jobs.len().max(1)) {
        let cmd = cmd.clone();
        let cursor = cursor.clone();
        let jobs = jobs.clone();
        let folder = folder.clone();
        let cancel = cancel.clone();
        let tx = tx.clone();
        handles.push(std::thread::spawn(move || loop {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let index = cursor.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(item) = jobs.get(index) else {
                return; // queue drained
            };
            let outcome = match item {
                PlaylistDownloadItem::Local { path, base_name } => {
                    let ext = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("m4a");
                    let dest = folder.join(format!("{base_name}.{ext}"));
                    if dest.exists() {
                        PlaylistDownloadOutcome::Skipped
                    } else if std::fs::copy(path, &dest).is_ok() {
                        PlaylistDownloadOutcome::Done
                    } else {
                        PlaylistDownloadOutcome::Failed(format!(
                            "copy failed: {}",
                            path.display()
                        ))
                    }
                }
                PlaylistDownloadItem::Online { video_id, base_name } => {
                    let template = folder.join(format!("{base_name}.%(ext)s"));
                    match download_audio_with_template(
                        &cmd,
                        video_id,
                        &template.display().to_string(),
                    ) {
                        DownloadOutcome::Saved => PlaylistDownloadOutcome::Done,
                        DownloadOutcome::Failed(e) => PlaylistDownloadOutcome::Failed(e),
                    }
                }
            };
            let _ = tx.send((index, outcome));
        }));
    }
    for handle in handles {
        let _ = handle.join();
    }
}

pub fn download_audio(
    cmd: &CommandTemplate,
    video_id: &str,
    folder: &std::path::Path,
    artist: &str,
    title: &str,
) -> DownloadOutcome {
    // "Artist - Title" output name; fall back to the bare title when the
    // artist is unknown. If the title already starts with the artist
    // (case-insensitive), don't prepend it a second time.
    let artist_known = !artist.trim().is_empty() && artist != "Unknown artist";
    let title_starts_with_artist =
        artist_known && title.to_lowercase().starts_with(&artist.to_lowercase());
    let base = if !artist_known || title_starts_with_artist {
        sanitize_filename_part(title)
    } else {
        format!(
            "{} - {}",
            sanitize_filename_part(artist),
            sanitize_filename_part(title)
        )
    };
    let url = format!("https://www.youtube.com/watch?v={video_id}");
    let output_template = folder.join(format!("{base}.%(ext)s"));

    // Attempt list (zero browser locking): mirrors stream URL resolution —
    // default client with broad formats first, then android_vr,web with
    // bestaudio/best, then cookies.txt if present.
    let mut attempts: Vec<Vec<String>> = Vec::new();
    let build_attempt = |fmt: &str,
                         extractor: Option<&str>,
                         cookies: Option<&std::path::PathBuf>|
     -> Vec<String> {
        let mut args = common_ytdlp_args();
        args.extend([
            "-f".to_owned(),
            fmt.to_owned(),
            "--no-playlist".to_owned(),
            "--windows-filenames".to_owned(),
            "-o".to_owned(),
            output_template.display().to_string(),
        ]);
        if let Some(extractor) = extractor {
            args.push("--extractor-args".to_owned());
            args.push(extractor.to_owned());
        }
        if let Some(path) = cookies {
            args.push("--cookies".to_owned());
            args.push(path.display().to_string());
        }
        args.push(url.clone());
        args
    };
    attempts.push(build_attempt(FORMAT_BESTAUDIO_M4A, None, None));
    attempts.push(build_attempt(FORMAT_BESTAUDIO, Some(CLIENT_ARGS_PRIMARY), None));
    attempts.push(build_attempt(FORMAT_BESTAUDIO_M4A, Some(CLIENT_ARGS_ANDROID), None));
    if let Some(cookies_path) = find_cookies_file() {
        attempts.push(build_attempt(
            FORMAT_BESTAUDIO_M4A,
            Some(CLIENT_ARGS_ANDROID),
            Some(&cookies_path),
        ));
    }

    let mut last_err = String::from("unknown yt-dlp error");
    for args in &attempts {
        let mut command = cmd.command();
        for arg in args {
            command.arg(arg);
        }
        let output = match command.output() {
            Ok(o) => o,
            Err(e) => return DownloadOutcome::Failed(format!("cannot run yt-dlp: {e}")),
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first_line = stderr.lines().next().unwrap_or("unknown yt-dlp error");
            last_err = clean_stream_error(first_line);
            continue; // gated or failed: try the next attempt
        }
        return DownloadOutcome::Saved;
    }
    DownloadOutcome::Failed(last_err)
}

/// Download one online track's audio to an EXACT user-chosen path (the
/// "Save Offline (.m4a)" save dialog). Same yt-dlp attempt chain as
/// `download_audio`, but the output template uses the full chosen file
/// path (extension stripped — yt-dlp appends the real container ext).
pub fn download_audio_to_path(
    cmd: &CommandTemplate,
    video_id: &str,
    path: &std::path::Path,
    _artist: &str,
    _title: &str,
) -> DownloadOutcome {
    let stem = path
        .with_extension("")
        .display()
        .to_string();
    download_audio_with_template(cmd, video_id, &format!("{stem}.%(ext)s"))
}

/// Run yt-dlp with an explicit output template through the standard
/// attempt chain (broad formats, android_vr/web, then cookies.txt).
fn download_audio_with_template(
    cmd: &CommandTemplate,
    video_id: &str,
    output_template: &str,
) -> DownloadOutcome {
    let url = format!("https://www.youtube.com/watch?v={video_id}");
    let mut attempts: Vec<Vec<String>> = Vec::new();
    let build_attempt = |fmt: &str,
                         extractor: Option<&str>,
                         cookies: Option<&std::path::PathBuf>|
     -> Vec<String> {
        let mut args = common_ytdlp_args();
        args.extend([
            "-f".to_owned(),
            fmt.to_owned(),
            "--no-playlist".to_owned(),
            "--windows-filenames".to_owned(),
            "-o".to_owned(),
            output_template.to_owned(),
        ]);
        if let Some(extractor) = extractor {
            args.push("--extractor-args".to_owned());
            args.push(extractor.to_owned());
        }
        if let Some(path) = cookies {
            args.push("--cookies".to_owned());
            args.push(path.display().to_string());
        }
        args.push(url.clone());
        args
    };
    attempts.push(build_attempt(FORMAT_BESTAUDIO_M4A, None, None));
    attempts.push(build_attempt(FORMAT_BESTAUDIO, Some(CLIENT_ARGS_PRIMARY), None));
    attempts.push(build_attempt(FORMAT_BESTAUDIO_M4A, Some(CLIENT_ARGS_ANDROID), None));
    if let Some(cookies_path) = find_cookies_file() {
        attempts.push(build_attempt(
            FORMAT_BESTAUDIO_M4A,
            Some(CLIENT_ARGS_ANDROID),
            Some(&cookies_path),
        ));
    }

    let mut last_err = String::from("unknown yt-dlp error");
    for args in &attempts {
        let mut command = cmd.command();
        for arg in args {
            command.arg(arg);
        }
        let output = match command.output() {
            Ok(o) => o,
            Err(e) => return DownloadOutcome::Failed(format!("cannot run yt-dlp: {e}")),
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first_line = stderr.lines().next().unwrap_or("unknown yt-dlp error");
            last_err = clean_stream_error(first_line);
            continue; // gated or failed: try the next attempt
        }
        return DownloadOutcome::Saved;
    }
    DownloadOutcome::Failed(last_err)
}

/// Strip characters Windows filenames reject, plus control glyphs.
fn sanitize_filename_part(text: &str) -> String {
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

/// Parse "mm:ss" or "h:mm:ss" into seconds; None otherwise.
fn parse_mmss(text: &str) -> Option<u32> {
    let parts: Vec<&str> = text.trim().split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    let mut total = 0u64;
    for part in parts {
        let n: u64 = part.trim().parse().ok()?;
        total = total * 60 + n;
    }
    Some(total as u32)
}

/// Strip the auto-generated " - Topic" suffix once from an artist name.
fn clean_topic_artist(name: &str) -> String {
    name.strip_suffix(" - Topic").unwrap_or(name).trim().to_owned()
}

/// Walk the InnerTube `next` response for `playlistPanelVideoRenderer`
/// rows (nesting shifts across client versions, so walk the whole tree).
fn parse_innertube_next(value: &serde_json::Value) -> Vec<OnlineTrack> {
    fn visit(node: &serde_json::Value, out: &mut Vec<serde_json::Value>) {
        match node {
            serde_json::Value::Object(map) => {
                for (k, v) in map {
                    if k == "playlistPanelVideoRenderer" {
                        out.push(v.clone());
                    }
                    visit(v, out);
                }
            }
            serde_json::Value::Array(arr) => {
                for v in arr {
                    visit(v, out);
                }
            }
            _ => {}
        }
    }
    let mut rows = Vec::new();
    visit(value, &mut rows);
    let mut tracks = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        let video_id = row
            .get("videoId")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();
        if video_id.len() != 11 || !seen.insert(video_id.clone()) {
            continue;
        }
        let title = row
            .pointer("/title/runs/0/text")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown title")
            .to_owned();
        let runs: Vec<String> = row
            .pointer("/longBylineText/runs")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|r| r.get("text").and_then(|t| t.as_str()))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let joined = runs.join("");
        let artist = joined
            .split(" \u{2022} ")
            .next()
            .map(|a| clean_topic_artist(a))
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| "Unknown artist".to_owned());
        let duration_secs = row
            .pointer("/lengthText/runs/0/text")
            .and_then(|v| v.as_str())
            .and_then(parse_mmss)
            .or_else(|| runs.iter().rev().find_map(|t| parse_mmss(t)))
            .unwrap_or(0);
        let thumbnail_url = row
            .pointer("/thumbnail/thumbnails")
            .and_then(|v| v.as_array())
            .and_then(|list| list.last())
            .and_then(|t| t.get("url"))
            .and_then(|u| u.as_str())
            .map(str::to_owned);
        tracks.push(OnlineTrack {
            id: video_id,
            title,
            channel: artist.clone(),
            raw_channel: artist,
            duration_secs,
            thumbnail_url,
        });
    }
    tracks
}

/// Fetch YouTube Music "Up Next" radio recommendations for a video via
/// the InnerTube `next` endpoint (WEB_REMIX client). Blocks; background
/// thread only.
pub fn innertube_radio(video_id: &str) -> Result<Vec<OnlineTrack>, String> {
    const ENDPOINT: &str = "https://music.youtube.com/youtubei/v1/next?prettyPrint=false";
    let body = serde_json::json!({
        "context": {
            "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": "1.20241127.01.00",
                "hl": "en",
                "gl": "MY",
            }
        },
        "videoId": video_id,
        "playlistId": format!("RDAMVM{video_id}"),
    });
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .timeout_global(Some(std::time::Duration::from_secs(8)))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64)")
        .build()
        .into();
    let mut response = agent
        .post(ENDPOINT)
        .header("Content-Type", "application/json")
        .send_json(body)
        .map_err(|e| format!("InnerTube next request failed: {e}"))?;
    let value: serde_json::Value = response
        .body_mut()
        .read_json()
        .map_err(|e| format!("InnerTube next parse failed: {e}"))?;
    Ok(parse_innertube_next(&value))
}

/// Full audio-fetch chain for one video, used at Play time. yt-dlp
/// resolves the direct stream URL; the download itself is parallel ranged
/// HTTP into the %TEMP% cache. A previously-learned URL is tried first so
/// replays skip yt-dlp entirely. Returns (audio bytes, effective URL).
/// A resolved direct stream URL together with the User-Agent header
/// `yt-dlp` signed/selected for it (falling back to `DESKTOP_STREAM_UA`
/// when `yt-dlp` does not report a per-format User-Agent).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedStream {
    pub url: String,
    pub user_agent: String,
}

/// One video's stream ready for rodio: decoder over the shared growable
/// buffer plus the abort handle that unblocks its pending reads on track
/// switch. Built from `PrefetchCache::resolve` + `open_stream_url_pub`.
pub struct PreparedStream {
    /// Live audio source (symphonia decoder over the buffer, or the ffmpeg
    /// PCM pipe for radio) — anything rodio can append.
    pub decoder: Box<dyn rodio::Source<Item = f32> + Send>,
    /// Handle that unblocks the decoder's pending reads on track switch.
    pub abort: crate::audio::StreamAbortHandle,
    /// The stream URL that actually worked (cache it for replays).
    pub url: String,
    /// The User-Agent header that matched the resolved stream.
    pub user_agent: String,
}

/// Public wrapper for the streaming-GET opener used by the play path:
/// resolve via `PrefetchCache`, then call this. Blocks until the initial
/// bytes are buffered; the rest of the track keeps streaming in the
/// background on the same open HTTP response.
pub fn open_stream_url_pub(
    video_id: &str,
    url: &str,
    user_agent: &str,
) -> Result<OpenedStream, String> {
    let ua = if user_agent.trim().is_empty() {
        DESKTOP_STREAM_UA
    } else {
        user_agent
    };
    open_stream_url(video_id, url, ua)
}

/// Open a fully prewarmed on-disk audio file directly, skipping yt-dlp
/// entirely: the URL resolve exists only to learn the cache file's
/// extension (m4a vs webm), so for a complete cache hit the player can
/// start in milliseconds instead of waiting ~2s for a resolve that is
/// discarded anyway. Returns `None` when the video isn't fully cached.
/// The returned URL/User-Agent are the cache file's path/empty (used only
/// for PreparedStream bookkeeping).
pub fn open_cached_stream(video_id: &str) -> Option<OpenedStream> {
    // Both cache extensions are probed; m4a is the common case.
    for ext in ["m4a", "webm"] {
        let path = stream_cache_dir().join(format!("{video_id}.{ext}"));
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.len() == 0 {
            continue;
        }
        let bytes = std::fs::read(&path).ok()?;
        let buffer = std::sync::Arc::new(crate::audio::StreamBuffer::new());
        buffer.push(bytes);
        buffer.finish();
        let total = buffer.final_len().unwrap_or(0) as u64;
        let decoder = decoder_over(buffer.clone(), Some(total)).ok()?;
        return Some(OpenedStream {
            decoder: Box::new(decoder),
            abort: crate::audio::StreamAbortHandle::new(buffer),
        });
    }
    None
}

/// User-Agent for direct googlevideo fetches: a full Chrome UA matching
/// yt-dlp's web extractor — the CDN validates the UA family against the
/// client that signed the URL, and a bare UA can draw 403s. Public so
/// persisted-URL seeding reuses the exact same agent.
pub const DESKTOP_STREAM_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

/// One video's stream ready for rodio: decoder built over the shared
/// buffer plus its abort handle.
pub struct OpenedStream {
    /// The live audio source, ready for rodio: either a symphonia decoder
    /// over the byte-capped buffer (native path) or the ffmpeg PCM pipe
    /// (s16le 44100Hz stereo, primary path when ffmpeg is installed).
    pub decoder: Box<dyn rodio::Source<Item = f32> + Send>,
    pub abort: crate::audio::StreamAbortHandle,
}

/// Cap on a live radio stream's in-RAM history: ~64 KB/s typical MP3/AAC
/// bitrate, so 32 MB holds roughly 8 minutes of backpressure headroom —
/// far more than the decoder ever needs, while RAM stays flat for hours.
pub const LIVE_STREAM_BUFFER_CAP: usize = 32 * 1024 * 1024;

/// Cached ffmpeg path: located at most once per session.
static FFMPEG_PATH: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

/// Locate an `ffmpeg` executable: next to the app binary, in the working
/// directory / manifest directory, or on `PATH` (std does no PATH lookup
/// for relative names on Windows, so probe candidates explicitly). The
/// result is cached in a OnceLock so the `where ffmpeg` probe runs at
/// most once per session, with CREATE_NO_WINDOW so no console flashes.
fn locate_ffmpeg() -> Option<PathBuf> {
    FFMPEG_PATH
        .get_or_init(|| {
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    candidates.push(dir.join("ffmpeg.exe"));
                    candidates.push(dir.join("ffmpeg"));
                    if let Some(manifest) = dir.parent() {
                        candidates.push(manifest.join("ffmpeg.exe"));
                        candidates.push(manifest.join("ffmpeg"));
                    }
                }
            }
            candidates.push(PathBuf::from("ffmpeg.exe"));
            candidates.push(PathBuf::from("ffmpeg"));
            for c in candidates {
                if c.is_file() {
                    return Some(c);
                }
                // Bare "ffmpeg" needs a PATH probe; CREATE_NO_WINDOW so the
                // `where.exe` console window never flashes.
                if c == PathBuf::from("ffmpeg") {
                    let (cmd, arg) = if cfg!(windows) {
                        ("where", "ffmpeg")
                    } else {
                        ("which", "ffmpeg")
                    };
                    let mut probe = Command::new(cmd);
                    probe.arg(arg);
                    #[cfg(windows)]
                    {
                        use std::os::windows::process::CommandExt;
                        probe.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
                    }
                    if probe
                        .output()
                        .map(|o| o.status.success())
                        .unwrap_or(false)
                    {
                        return Some(c);
                    }
                }
            }
            None
        })
        .clone()
}

/// Open a LIVE radio stream (`stream_url`) for progressive playback.
/// Preferred path: `ffmpeg` transcodes the station (often AAC/ADTS or HLS)
/// to plain MP3 on stdout, which symphonia decodes reliably. When ffmpeg
/// is NOT installed, fall back to the direct `ureq` HTTP stream — the
/// bundled symphonia build now natively decodes ADTS AAC + MP3, so radio
/// plays out-of-the-box with zero external binaries. Chunks land in the
/// shared StreamBuffer (byte-capped so RAM stays flat); on abort (station
/// switch / Stop) the ffmpeg child is killed and reaped — no orphans.
/// Blocks only until the decoder can probe the format; the caller runs
/// this on a background thread so the UI never stalls.
/// Convenience wrapper without fallbacks (kept for tests/tools).
#[allow(dead_code)]
pub fn open_live_stream_url(url: &str) -> Result<OpenedStream, String> {
    open_live_stream_url_inner(url, &[])
}

/// Try `stream_url` then each fallback in order, reporting every failure
/// so the toast shows which endpoints were attempted.
pub fn open_live_stream_with_fallbacks(
    stream_url: &str,
    fallback_urls: &[String],
) -> Result<OpenedStream, String> {
    open_live_stream_url_inner(stream_url, fallback_urls)
}

fn open_live_stream_url_inner(url: &str, fallbacks: &[String]) -> Result<OpenedStream, String> {
    let mut attempts: Vec<String> = vec![url.to_owned()];
    attempts.extend(fallbacks.iter().cloned());
    let mut errors: Vec<String> = Vec::new();
    for (i, attempt) in attempts.iter().enumerate() {
        match open_live_stream_single(attempt) {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                errors.push(format!("[{}] {}", i + 1, err));
            }
        }
    }
    Err(errors.join(" | "))
}

/// Open ONE live-stream endpoint. Validates the response Content-Type
/// before decoding: HTML error pages and .m3u8 HLS playlists are rejected
/// outright instead of being fed to rodio.
fn open_live_stream_single(url: &str) -> Result<OpenedStream, String> {
    #[cfg(windows)]
    {
        return open_live_stream_direct(url);
    }
    #[cfg(not(windows))]
    match locate_ffmpeg() {
        Some(ffmpeg) => open_live_stream_ffmpeg(&ffmpeg, url),
        None => open_live_stream_direct(url),
    }
}

/// Direct HTTP path: ONE open-ended GET pumped into the capped buffer.
/// No Icy-MetaData (pure raw AAC/MP3 frames for symphonia), per-phase
/// timeouts only — a live broadcast never gets a total lifetime cap.
/// Shared HTTP agent for live-radio streams, reused across station switches
/// so connections/roots aren't rebuilt each time. `no_delay(true)` (TCP
/// NODELAY) delivers small AAC packets immediately instead of letting the
/// OS stack buffer them — measurable on 512-byte probe windows.
fn radio_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .provider(ureq::tls::TlsProvider::NativeTls)
                    .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                    .build(),
            )
            // IPv4 only: Windows IPv6 stalls (no route / broken NDP) are the
            // main cause of "timeout: connect" on these stations.
            .ip_family(ureq::config::IpFamily::Ipv4Only)
            // Diagnostics show revma needs ~12-25s (multiple A-record tries +
            // TLS + edge redirect); 6s/15s were too tight.
            .timeout_connect(Some(std::time::Duration::from_secs(25)))
            .timeout_recv_response(Some(std::time::Duration::from_secs(25)))
            .max_redirects(5)
            .no_delay(true)
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64)")
            .build()
            .into()
    })
}

fn open_live_stream_direct(url: &str) -> Result<OpenedStream, String> {
    use std::io::Read as _;
    let buffer = std::sync::Arc::new(crate::audio::StreamBuffer::new());
    buffer.set_live_cap(LIVE_STREAM_BUFFER_CAP);

    let response = radio_agent()
        .get(url)
        .header("Icy-MetaData", "0")
        .call()
        .map_err(|e| format!("connect failed ({e})"))?;
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    // Validate BEFORE decoding: HTML error pages and .m3u8 HLS playlists
    // must advance to the next fallback instead of entering rodio.
    if content_type.contains("text/html") {
        return Err("endpoint returned an HTML page (not audio)".to_owned());
    }
    if content_type.contains("mpegurl") || content_type.contains("playlist") {
        return Err("endpoint returned an HLS playlist (.m3u8), not audio".to_owned());
    }
    let mut reader = response.into_body().into_reader();
    eprintln!(
        "[radio] connected ({}), probing with initial bytes...",
        content_type
    );

    // Initial chunk: 512 bytes covers one ADTS frame (~23-45 ms of stream
    // data at typical radio bitrates) — decoding begins almost instantly
    // (2 KB took ~0.25s, 8 KB ~1s at the measured ~9 KB/s radio bitrate).
    const PROBE_BYTES: usize = 512;
    let mut initial = Vec::with_capacity(PROBE_BYTES);
    let mut chunk = vec![0u8; 32 * 1024];
    while initial.len() < PROBE_BYTES {
        let n = reader
            .read(&mut chunk)
            .map_err(|e| format!("radio stream read failed: {e}"))?;
        if n == 0 {
            break;
        }
        initial.extend_from_slice(&chunk[..n]);
    }
    eprintln!("[radio] probe bytes received: {}", initial.len());
    if initial.is_empty() {
        return Err("radio stream was empty".to_owned());
    }
    // AAC/ADTS streams: discard any leading bytes BEFORE the first valid
    // ADTS sync header (0xFFF...) so the decoder starts on a clean frame.
    // A connection opened mid-frame (or server-side prepend) makes
    // new_aac stall or end silently otherwise. Detected by content-type
    // OR an ADTS syncword present anywhere in the probe (covers servers
    // that answer a generic application/octet-stream).
    let aac_detected = is_aac_content_type(&content_type)
        || initial
            .windows(2)
            .any(|w| w[0] == 0xFF && (w[1] & 0xF0) == 0xF0);
    let initial = if aac_detected {
        let sync_pos = initial
            .windows(2)
            .position(|w| w[0] == 0xFF && (w[1] & 0xF0) == 0xF0);
        match sync_pos {
            Some(0) => initial, // already starts on a frame boundary
            Some(p) => {
                eprintln!("[radio] skipped {} pre-sync bytes", p);
                initial.split_off(p)
            }
            None => {
                // No sync header in the first chunk: let the decoder try
                // anyway (could be an ID3 tag the reader skips itself).
                initial
            }
        }
    } else {
        initial
    };
    buffer.push(initial);

    // Pump the broadcast forever (until abort): 64 KB reads into the
    // capped buffer. Errors stall the decoder just like the YouTube path.
    let buffer_for_pump = buffer.clone();
    std::thread::spawn(move || {
        loop {
            if buffer_for_pump.is_aborted() {
                break;
            }
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buffer_for_pump.push(chunk[..n].to_vec()),
                Err(_) => break, // stall/transport error: decoder stalls too
            }
        }
        buffer_for_pump.finish();
    });

    finish_live_stream(&content_type, buffer)
}

/// A rodio Source over ffmpeg's s16le stereo PCM stdout: reads raw i16
/// samples at 44100 Hz, converting endianness-neutral little-endian pairs.
/// Killing/reaping the ffmpeg child happens on Drop (and on explicit
/// `kill()`), so no orphan ffmpeg.exe survives a station switch or Stop.
struct FfmpegPcmSource {
    reader: std::process::ChildStdout,
    child: Option<std::process::Child>,
    /// Single leftover i16 from an odd byte read (pipe boundaries).
    pending_byte: Option<u8>,
}

impl FfmpegPcmSource {
    fn kill(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.child = None;
    }
}

impl Drop for FfmpegPcmSource {
    fn drop(&mut self) {
        self.kill();
    }
}

impl Iterator for FfmpegPcmSource {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        use std::io::Read as _;
        // Two bytes per sample, little-endian (s16le). Interleave-safe:
        // an odd leftover byte pairs with the next read's first byte.
        // rodio 0.23's Source requires Item = Sample (= f32).
        let lo = self.pending_byte.take().or_else(|| {
            let mut b = [0u8; 1];
            self.reader.read_exact(&mut b).ok()?;
            Some(b[0])
        })?;
        let mut hi = [0u8; 1];
        self.reader.read_exact(&mut hi).ok()?;
        Some(f32::from(i16::from_le_bytes([lo, hi[0]])))
    }
}

impl rodio::Source for FfmpegPcmSource {
    fn current_span_len(&self) -> Option<usize> {
        // Unknown span boundaries for a pipe: let rodio poll naturally.
        None
    }
    fn channels(&self) -> std::num::NonZero<u16> {
        std::num::NonZero::new(2).unwrap()
    }
    fn sample_rate(&self) -> std::num::NonZero<u32> {
        std::num::NonZero::new(44100u32).unwrap()
    }
    fn total_duration(&self) -> Option<std::time::Duration> {
        None // live: unbounded
    }
}

/// ffmpeg path: spawn the transcoder and wrap its stdout (s16le 44100 Hz
/// stereo PCM) directly as a rodio source — Revma AAC, StreamTheWorld, and
/// HLS streams all decode identically, no symphonia AAC stalls possible.
fn open_live_stream_ffmpeg(ffmpeg: &Path, url: &str) -> Result<OpenedStream, String> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-reconnect",
        "1",
        "-reconnect_streamed",
        "1",
        "-reconnect_delay_max",
        "2",
        "-i",
        url,
        "-vn",
        "-f",
        "s16le",
        "-ac",
        "2",
        "-ar",
        "44100",
        "pipe:1",
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("ffmpeg spawn failed: {e}"))?;
    let reader = child.stdout.take().ok_or("ffmpeg stdout unavailable")?;

    // Abort handle semantics: when the decode chain is torn down (station
    // switch / Stop), the source is dropped → Drop kills + reaps ffmpeg.
    // The handle exists for interface compatibility with the native path.
    let abort = crate::audio::StreamAbortHandle::new(std::sync::Arc::new(
        crate::audio::StreamBuffer::new(),
    ));
    abort.abort(); // native buffer unused on this path
    let source = FfmpegPcmSource {
        reader,
        child: Some(child),
        pending_byte: None,
    };
    let decoder =
        Box::new(source) as Box<dyn rodio::Source<Item = f32> + Send>;
    Ok(OpenedStream { decoder, abort })
}

/// Shared tail of both live-stream paths: build the rodio decoder over
/// the capped buffer. ALL AAC streams (audio/aac, audio/aacp, audio/x-aac
/// — Revma AND StreamTheWorld/Triton like BFM 89.9 & 988) go straight
/// through AdtsAacSource (native CMSAACDecMFT HE-AAC decoding) instead of
/// rodio's generic format probe, which can mis-probe raw ADTS streams.
/// The probe reads at most 32 KB (never EOF, never the 32 MB cap); a
/// failed decode aborts the stream immediately so the UI never hangs on
/// "Connecting...", and the exact error is returned for the toast so
/// network vs. decoder failures are distinguishable.
fn finish_live_stream(
    content_type: &str,
    buffer: std::sync::Arc<crate::audio::StreamBuffer>,
) -> Result<OpenedStream, String> {
    buffer.set_probe_limit(32 * 1024);
    let make_cursor = || crate::audio::StreamCursor::new(buffer.clone(), u64::MAX);
    let decoder: Box<dyn rodio::Source<Item = f32> + Send> =
        if is_aac_content_type(content_type) {
            buffer.finish_probe();
            match AdtsAacSource::new(make_cursor()) {
                Ok(src) => Box::new(src),
                Err(adts_err) => {
                    buffer.abort();
                    return Err(format!("Audio decode error (ADTS): {adts_err}"));
                }
            }
        } else {
            let mut builder = rodio::Decoder::builder()
                .with_data(make_cursor())
                .with_seekable(false);
            if content_type.contains("mpeg") || content_type.contains("mp3") {
                builder = builder.with_hint("mp3");
            }
            match builder.build() {
                Ok(d) => {
                    buffer.finish_probe();
                    Box::new(d)
                }
                Err(e) => {
                    buffer.abort();
                    return Err(format!("Audio decode error: {e}"));
                }
            }
        };
    Ok(OpenedStream {
        decoder: Box::new(decoder),
        abort: crate::audio::StreamAbortHandle::new(buffer),
    })
}

/// True when the stream's Content-Type identifies an AAC (ADTS) payload:
/// audio/aac, audio/aacp, audio/x-aac and their parameterized variants.
/// StreamTheWorld (BFM 89.9, 988) answers audio/aacp; Revma answers
/// audio/aac.
fn is_aac_content_type(content_type: &str) -> bool {
    content_type.contains("aac")
}

struct AdtsAacSource {
    cursor: crate::audio::StreamCursor,
    sample_rate: u32,
    channels: u16,
    samples: Vec<f32>,
    idx: usize,
    /// Windows Media Foundation AAC/HE-AAC decoder (preferred). `None`
    /// means the symphonia fallback below is in charge.
    #[cfg(windows)]
    mft: Option<MftAacDecoder>,
    /// Pure-Rust symphonia AAC decoder, created lazily on non-Windows or
    /// when the Media Foundation path fails at init or mid-stream.
    sym: Option<Box<dyn symphonia::core::codecs::Decoder>>,
}

/// One parsed ADTS frame: header fields plus the raw AAC payload.
struct AdtsFrame {
    sample_rate: u32,
    channels: u16,
    /// Frequency index from the ADTS header (for the AudioSpecificConfig).
    freq_idx: u8,
    /// MPEG-4 audio object type: 2 = AAC-LC.
    profile_objecttype: u8,
    chan_cfg: u8,
    payload: Vec<u8>,
}

impl AdtsAacSource {
    fn read_next_frame(cursor: &mut crate::audio::StreamCursor) -> Result<AdtsFrame, String> {
        use std::io::Read as _;
        const RATES: [u32; 13] = [
            96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
            7350,
        ];
        // Scan for 0xFFF syncword.
        let mut b0 = [0u8; 1];
        let mut b1 = [0u8; 1];
        loop {
            cursor
                .read_exact(&mut b0)
                .map_err(|e| format!("ADTS sync EOF: {e}"))?;
            if b0[0] != 0xFF {
                continue;
            }
            cursor
                .read_exact(&mut b1)
                .map_err(|e| format!("ADTS sync EOF: {e}"))?;
            if (b1[0] & 0xF0) == 0xF0 {
                break;
            }
        }
        let mut rest = [0u8; 5];
        cursor
            .read_exact(&mut rest)
            .map_err(|e| format!("ADTS header EOF: {e}"))?;
        let hdr = [b0[0], b1[0], rest[0], rest[1], rest[2], rest[3], rest[4]];
        let has_crc = (hdr[1] & 0x01) == 0;
        let header_len = if has_crc { 9 } else { 7 };
        if has_crc {
            let mut crc = [0u8; 2];
            cursor
                .read_exact(&mut crc)
                .map_err(|e| format!("ADTS CRC EOF: {e}"))?;
        }
        let freq_idx = (hdr[2] >> 2) & 0x0F;
        let sample_rate = *RATES.get(freq_idx as usize).unwrap_or(&44100);
        let profile_objecttype = (hdr[2] >> 6) + 1;
        let chan_cfg = ((hdr[2] & 0x01) << 2) | (hdr[3] >> 6);
        let channels = if chan_cfg == 1 { 1 } else { 2 };
        let frame_len = (((hdr[3] & 0x03) as usize) << 11)
            | ((hdr[4] as usize) << 3)
            | ((hdr[5] as usize) >> 5);
        if frame_len <= header_len {
            return Err(format!("invalid ADTS frame_len={frame_len}"));
        }
        let mut payload = vec![0u8; frame_len - header_len];
        cursor
            .read_exact(&mut payload)
            .map_err(|e| format!("ADTS payload EOF: {e}"))?;
        Ok(AdtsFrame {
            sample_rate,
            channels,
            freq_idx,
            profile_objecttype,
            chan_cfg,
            payload,
        })
    }

    fn new(mut cursor: crate::audio::StreamCursor) -> Result<Self, String> {
        let first = Self::read_next_frame(&mut cursor)?;
        let mut src = Self {
            cursor,
            sample_rate: first.sample_rate,
            channels: first.channels,
            samples: Vec::new(),
            idx: 0,
            #[cfg(windows)]
            mft: None,
            sym: None,
        };
        // Windows first: the built-in CMSAACDecMFT handles HE-AAC + SBR
        // (output at 44100 Hz) which symphonia cannot; fall back to
        // symphonia on any init or decode failure.
        #[cfg(windows)]
        {
            match MftAacDecoder::new(&first) {
                Ok(mut mft) => match mft.decode(&first.payload) {
                    Ok(decoded) => {
                        src.sample_rate = mft.sample_rate;
                        src.channels = mft.channels;
                        src.samples = decoded;
                        src.mft = Some(mft);
                        return Ok(src);
                    }
                    Err(err) => {
                        eprintln!(
                            "[radio] CMSAACDecMFT fallback reason: {err:?} (first-frame decode failed); using symphonia"
                        );
                        drop(mft);
                    }
                },
                Err(err) => {
                    eprintln!(
                        "[radio] CMSAACDecMFT fallback reason: {err:?} (init failed); using symphonia"
                    );
                }
            }
        }
        src.decode_payload(&first.payload)?;
        Ok(src)
    }

    fn make_sym_decoder(
        &self,
    ) -> Result<Box<dyn symphonia::core::codecs::Decoder>, String> {
        use symphonia::core::audio::Channels;
        use symphonia::core::codecs::{CODEC_TYPE_AAC, CodecParameters, DecoderOptions};
        let ch_mask = if self.channels == 1 {
            Channels::FRONT_CENTRE
        } else {
            Channels::FRONT_LEFT | Channels::FRONT_RIGHT
        };
        let mut params = CodecParameters::new();
        params
            .for_codec(CODEC_TYPE_AAC)
            .with_sample_rate(self.sample_rate)
            .with_channels(ch_mask);
        symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .map_err(|e| format!("symphonia AAC init: {e}"))
    }

    fn decode_payload(&mut self, payload: &[u8]) -> Result<(), String> {
        // Media Foundation path; a mid-stream decode failure permanently
        // switches to the symphonia decoder for the rest of the stream.
        #[cfg(windows)]
        if let Some(mft) = &mut self.mft {
            match mft.decode(payload) {
                Ok(decoded) => {
                    self.samples = decoded;
                    self.idx = 0;
                    return Ok(());
                }
                Err(err) => {
                    eprintln!(
                        "[radio] CMSAACDecMFT fallback reason: {err:?} (mid-stream decode failed); switching to symphonia"
                    );
                    self.mft = None;
                }
            }
        }
        if self.sym.is_none() {
            self.sym = Some(self.make_sym_decoder()?);
        }
        let sym = self.sym.as_mut().unwrap();
        use symphonia::core::audio::SampleBuffer;
        use symphonia::core::formats::Packet;
        let pkt = Packet::new_from_slice(0, 0, 0, payload);
        let decoded = sym
            .decode(&pkt)
            .map_err(|e| format!("symphonia AAC decode: {e}"))?;
        let spec = *decoded.spec();
        let mut sbuf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        sbuf.copy_interleaved_ref(decoded);
        self.samples.clear();
        self.samples.extend_from_slice(sbuf.samples());
        self.idx = 0;
        Ok(())
    }
}

impl Drop for AdtsAacSource {
    fn drop(&mut self) {
        // Dropping the MFT wrapper releases the IMFTransform and balances
        // the CoInitializeEx call made on the decode thread.
        #[cfg(windows)]
        {
            self.mft = None;
        }
    }
}

/// Windows-only AAC/HE-AAC decoder built on the OS CMSAACDecMFT transform:
/// raw AAC payload type (MF_MT_AAC_PAYLOAD_TYPE = 0) so multi-block HE-AAC
/// + SBR frames decode natively at 44100 Hz.
#[cfg(windows)]
struct MftAacDecoder {
    mft: windows::Win32::Media::MediaFoundation::IMFTransform,
    sample_rate: u32,
    channels: u16,
    out_bytes_per_sample: u32,
    out_is_float: bool,
    /// Caller-allocated output sample + buffer. CMSAACDecMFT does NOT set
    /// MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, so ProcessOutput requires
    /// pSample to point at a pre-allocated IMFSample of at least
    /// GetOutputStreamInfo().cbSize bytes — passing None fails with
    /// E_INVALIDARG (0x80070057).
    out_sample: windows::Win32::Media::MediaFoundation::IMFSample,
    out_buf: windows::Win32::Media::MediaFoundation::IMFMediaBuffer,
    /// True when this thread's CoInitializeEx succeeded (S_OK/S_FALSE) and
    /// must be balanced with CoUninitialize.
    owns_com: bool,
}

#[cfg(windows)]
impl MftAacDecoder {
    fn new(frame: &AdtsFrame) -> Result<Self, String> {
        use windows::Win32::Media::MediaFoundation::{
            MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
            MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_USER_DATA, MFCreateMediaType,
            MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFAudioFormat_AAC,
            MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
            IMFTransform,
        };
        use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoInitializeEx};

        // AudioSpecificConfig: 5-bit object type + 4-bit freq index +
        // 4-bit channel config, packed into 2 bytes.
        let asc: [u8; 2] = [
            ((frame.profile_objecttype << 3) | (frame.freq_idx >> 1)) as u8,
            (((frame.freq_idx & 0x01) << 7) | (frame.chan_cfg << 3)) as u8,
        ];
        // CMSAACDecMFT expects MF_MT_USER_DATA to be a full HEAACWAVEINFO:
        // a 12-byte WAVEFORMATEX-style header (wFormatTag/payload type 0,
        // profile level 0xFE = unspecified, struct type 0, reserved) with
        // the 2-byte AudioSpecificConfig appended — 14 bytes total. A bare
        // 2-byte ASC makes the MFT reject the input type on some streams.
        let mut user_data = vec![0u8; 14];
        user_data[2] = 0xFE; // wAudioProfileLevelIndication = unspecified
        user_data[12] = asc[0];
        user_data[13] = asc[1];

        // MTA: the AAC MFT is free-threaded; S_OK/S_FALSE means we must
        // balance with CoUninitialize, a changed-mode failure means COM
        // was already up on this thread (leave it alone).
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let owns_com = hr.is_ok() || hr == windows::core::HRESULT(1);

        let init = || -> Result<Self, String> {
            let clsid = windows::core::GUID::from_u128(0x32D186A7_218F_4C75_8876_DD77273A8999);
            let mft: IMFTransform = unsafe {
                windows::Win32::System::Com::CoCreateInstance::<_, IMFTransform>(
                    &clsid,
                    None,
                    CLSCTX_INPROC_SERVER,
                )
            }
            .map_err(|e| format!("CoCreateInstance(CMSAACDecMFT): {e}"))?;

            // Input type: raw AAC payload with the ASC in MF_MT_USER_DATA.
            let in_type = unsafe { MFCreateMediaType() }
                .map_err(|e| format!("MFCreateMediaType: {e}"))?;
            unsafe {
                in_type
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                    .map_err(|e| format!("SetGUID(MAJOR_TYPE): {e}"))?;
                in_type
                    .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
                    .map_err(|e| format!("SetGUID(SUBTYPE): {e}"))?;
                in_type
                    .SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)
                    .map_err(|e| format!("SetUINT32(PAYLOAD_TYPE): {e}"))?;
                in_type
                    .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, frame.sample_rate)
                    .map_err(|e| format!("SetUINT32(SAMPLES_PER_SECOND): {e}"))?;
                in_type
                    .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, frame.channels as u32)
                    .map_err(|e| format!("SetUINT32(NUM_CHANNELS): {e}"))?;
                in_type
                    .SetBlob(&MF_MT_USER_DATA, &user_data)
                    .map_err(|e| format!("SetBlob(USER_DATA): {e}"))?;
                mft.SetInputType(0, &in_type, 0)
                    .map_err(|e| format!("SetInputType: {e}"))?;
            }

            // Output type: scan ALL available output types (not just index
            // 0 — the MFT exposes the 22050 Hz core rate first for HE-AAC)
            // and pick float over PCM, preferring rates >= 44100 (SBR
            // output) or the highest available rate.
            let mut best: Option<(u32, bool, windows::Win32::Media::MediaFoundation::IMFMediaType)> =
                None; // (sample_rate, is_float, type)
            for idx in 0..16u32 {
                let t = match unsafe { mft.GetOutputAvailableType(0, idx) } {
                    Ok(t) => t,
                    Err(_) => break,
                };
                let sub = unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.unwrap_or_default();
                let is_float = sub == windows::Win32::Media::MediaFoundation::MFAudioFormat_Float;
                let is_pcm = sub == windows::Win32::Media::MediaFoundation::MFAudioFormat_PCM;
                if !is_float && !is_pcm {
                    continue;
                }
                let rate = unsafe { t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND) }.unwrap_or(0);
                let better = match &best {
                    None => true,
                    Some((best_rate, best_float, _)) => {
                        // Float beats PCM; among same format, >=44100 beats
                        // below, then simply the higher rate.
                        (*best_float, *best_rate >= 44100, *best_rate)
                            < (is_float, rate >= 44100, rate)
                    }
                };
                if better {
                    best = Some((rate, is_float, t));
                }
            }
            let (rate_hint, out_is_float, out_type) =
                best.ok_or("no PCM/float output type on CMSAACDecMFT")?;
            unsafe {
                mft.SetOutputType(0, &out_type, 0)
                    .map_err(|e| format!("SetOutputType: {e}"))?;
            }

            // Read back the ACTUAL negotiated output: HE-AAC with implicit
            // SBR reports 44100 here even for a 22050 Hz core stream.
            let cur = unsafe { mft.GetOutputCurrentType(0) }
                .map_err(|e| format!("GetOutputCurrentType: {e}"))?;
            let sample_rate = unsafe { cur.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND) }
                .unwrap_or(rate_hint.max(frame.sample_rate));
            let channels = unsafe { cur.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS) }
                .unwrap_or(frame.channels as u32)
                .max(1);
            let out_bytes_per_sample = if out_is_float { 4 } else { 2 };
            eprintln!(
                "[radio] MFT init ok: input {} Hz -> output {} Hz, {} ch, {}",
                frame.sample_rate,
                sample_rate,
                channels,
                if out_is_float { "f32" } else { "s16" }
            );

            unsafe {
                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                    .map_err(|e| format!("BEGIN_STREAMING: {e}"))?;
                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                    .map_err(|e| format!("START_OF_STREAM: {e}"))?;
            }

            // Allocate the caller-side output sample up front (see the
            // field docs): size comes from GetOutputStreamInfo, floored at
            // 32 KB so an SBR rate switch never outgrows it.
            let out_info = unsafe {
                mft
                    .GetOutputStreamInfo(0)
                    .map_err(|e| format!("GetOutputStreamInfo: {e}"))?
            };
            let out_cap = out_info.cbSize.max(32 * 1024);
            let out_buf = unsafe {
                MFCreateMemoryBuffer(out_cap)
                    .map_err(|e| format!("MFCreateMemoryBuffer(out): {e}"))?
            };
            let out_sample = unsafe {
                MFCreateSample().map_err(|e| format!("MFCreateSample(out): {e}"))?
            };
            unsafe {
                out_sample
                    .AddBuffer(&out_buf)
                    .map_err(|e| format!("out AddBuffer: {e}"))?;
            }
            eprintln!(
                "[radio] MFT init/decode status: output sample allocated ({} bytes)",
                out_cap
            );

            Ok(Self {
                mft,
                sample_rate,
                channels: channels as u16,
                out_bytes_per_sample,
                out_is_float,
                out_sample,
                out_buf,
                owns_com,
            })
        };
        match init() {
            Ok(dec) => Ok(dec),
            Err(err) => {
                eprintln!("[radio] MFT init/decode status: init failed — {err:?}");
                if owns_com {
                    unsafe { windows::Win32::System::Com::CoUninitialize() };
                }
                Err(err)
            }
        }
    }

    /// Feed one raw AAC payload (ADTS header already stripped) and drain
    /// all available output as interleaved f32 samples.
    fn decode(&mut self, payload: &[u8]) -> Result<Vec<f32>, String> {
        use windows::Win32::Media::MediaFoundation::{
            MFCreateMemoryBuffer, MFCreateSample, MF_E_TRANSFORM_NEED_MORE_INPUT,
            MF_E_TRANSFORM_STREAM_CHANGE, MFT_OUTPUT_DATA_BUFFER,
        };
        unsafe {
            let sample = MFCreateSample().map_err(|e| format!("MFCreateSample: {e}"))?;
            let buf = MFCreateMemoryBuffer(payload.len().max(1) as u32)
                .map_err(|e| format!("MFCreateMemoryBuffer: {e}"))?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let _ = buf
                .Lock(&mut ptr, None, None)
                .map_err(|e| format!("buffer Lock: {e}"))?;
            std::ptr::copy_nonoverlapping(payload.as_ptr(), ptr, payload.len());
            let _ = buf.Unlock();
            let _ = buf.SetCurrentLength(payload.len() as u32);
            sample
                .AddBuffer(&buf)
                .map_err(|e| format!("AddBuffer: {e}"))?;
            self.mft
                .ProcessInput(0, &sample, 0)
                .map_err(|e| format!("ProcessInput: {e}"))?;

            let mut out_samples: Vec<f32> = Vec::new();
            loop {
                // Caller-allocated output sample (CMSAACDecMFT does not set
                // MFT_OUTPUT_STREAM_PROVIDES_SAMPLES): reset its length to 0
                // so the MFT writes into it from the start each call.
                let _ = self.out_buf.SetCurrentLength(0);
                let mut out = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(Some(self.out_sample.clone())),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                match self.mft.ProcessOutput(0, &mut out, &mut status) {
                    Ok(()) => {
                        // Release the ManuallyDrop wrappers without dropping
                        // the COM references we still own in self.
                        let released_sample =
                            std::mem::ManuallyDrop::take(&mut out[0].pSample);
                        drop(released_sample);
                        let _ = std::mem::ManuallyDrop::take(&mut out[0].pEvents);
                        let len = self
                            .out_buf
                            .GetCurrentLength()
                            .map_err(|e| format!("out GetCurrentLength: {e}"))?;
                        if len > 0 {
                            let mut optr: *mut u8 = std::ptr::null_mut();
                            self.out_buf
                                .Lock(&mut optr, None, None)
                                .map_err(|e| format!("output Lock: {e}"))?;
                            let bytes = std::slice::from_raw_parts(optr, len as usize);
                            if self.out_is_float {
                                for chunk in bytes.chunks_exact(4) {
                                    out_samples.push(f32::from_le_bytes([
                                        chunk[0], chunk[1], chunk[2], chunk[3],
                                    ]));
                                }
                            } else {
                                for chunk in bytes.chunks_exact(2) {
                                    let v = i16::from_le_bytes([chunk[0], chunk[1]]);
                                    out_samples.push(v as f32 / 32768.0);
                                }
                            }
                            let _ = self.out_buf.Unlock();
                        }
                        continue;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        // HE-AAC SBR detected mid-stream: the output rate
                        // doubles (22050 -> 44100). Re-negotiate the output
                        // type and refresh our reported rate/channels so the
                        // rodio Source keeps resampling correctly.
                        self.renegotiate_output()?;
                        continue;
                    }
                    Err(e) => {
                        let msg = format!("ProcessOutput: {e}");
                        eprintln!("[radio] MFT init/decode status: {msg}");
                        return Err(msg);
                    }
                }
            }
            Ok(out_samples)
        }
    }

    /// Re-negotiate the output type after `MF_E_TRANSFORM_STREAM_CHANGE`
    /// (HE-AAC SBR rate switch) and update the reported rate/channels so
    /// rodio keeps resampling correctly.
    fn renegotiate_output(&mut self) -> Result<(), String> {
        use windows::Win32::Media::MediaFoundation::{
            MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_SUBTYPE,
            MFAudioFormat_Float, MFAudioFormat_PCM,
        };
        unsafe {
            let mut best: Option<(u32, bool, windows::Win32::Media::MediaFoundation::IMFMediaType)> =
                None;
            for idx in 0..16u32 {
                let t = match self.mft.GetOutputAvailableType(0, idx) {
                    Ok(t) => t,
                    Err(_) => break,
                };
                let sub = t.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
                let is_float = sub == MFAudioFormat_Float;
                let is_pcm = sub == MFAudioFormat_PCM;
                if !is_float && !is_pcm {
                    continue;
                }
                let rate = t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(0);
                let better = match &best {
                    None => true,
                    Some((best_rate, best_float, _)) => {
                        (*best_float, *best_rate >= 44100, *best_rate)
                            < (is_float, rate >= 44100, rate)
                    }
                };
                if better {
                    best = Some((rate, is_float, t));
                }
            }
            let (rate, is_float, out_type) =
                best.ok_or("STREAM_CHANGE: no PCM/float output type available")?;
            self.mft
                .SetOutputType(0, &out_type, 0)
                .map_err(|e| format!("STREAM_CHANGE SetOutputType: {e}"))?;
            let cur = self
                .mft
                .GetOutputCurrentType(0)
                .map_err(|e| format!("STREAM_CHANGE GetOutputCurrentType: {e}"))?;
            let actual_rate = cur
                .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                .unwrap_or(rate);
            let channels = cur
                .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                .unwrap_or(self.channels as u32)
                .max(1);
            eprintln!(
                "[radio] MFT init/decode status: STREAM_CHANGE renegotiated output {} Hz, {} ch (was {} Hz)",
                actual_rate, channels, self.sample_rate
            );
            self.sample_rate = actual_rate;
            self.channels = channels as u16;
            self.out_is_float = is_float;
            self.out_bytes_per_sample = if is_float { 4 } else { 2 };
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for MftAacDecoder {
    fn drop(&mut self) {
        // Dropping the struct releases the IMFTransform COM reference.
        if self.owns_com {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

// SAFETY: the decoder is created, used, and dropped entirely on the audio
// decode thread; the IMFTransform interface pointer never crosses threads
// even though the windows crate's blanket Send impl is conservative.
#[cfg(windows)]
unsafe impl Send for MftAacDecoder {}

impl Iterator for AdtsAacSource {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        while self.idx >= self.samples.len() {
            let frame = Self::read_next_frame(&mut self.cursor).ok()?;
            if frame.sample_rate != self.sample_rate || frame.channels != self.channels {
                // Config change mid-stream: symphonia's decoder was built on
                // the first frame's parameters, so it must be rebuilt. (The
                // MFT path reconfigures itself and is left alone.)
                if self.sym.is_some() {
                    #[cfg(windows)]
                    if self.mft.is_some() {
                        // MFT still active: it handles reconfig internally.
                    } else {
                        self.sample_rate = frame.sample_rate;
                        self.channels = frame.channels;
                        self.sym = None;
                    }
                    #[cfg(not(windows))]
                    {
                        self.sample_rate = frame.sample_rate;
                        self.channels = frame.channels;
                        self.sym = None;
                    }
                }
            }
            if self.decode_payload(&frame.payload).is_err() {
                continue;
            }
        }
        let s = *self.samples.get(self.idx)?;
        self.idx += 1;
        Some(s)
    }
}

impl rodio::Source for AdtsAacSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> std::num::NonZero<u16> {
        std::num::NonZero::new(self.channels.max(1)).unwrap()
    }
    fn sample_rate(&self) -> std::num::NonZero<u32> {
        std::num::NonZero::new(self.sample_rate.max(1)).unwrap()
    }
    fn total_duration(&self) -> Option<std::time::Duration> {
        None
    }
}

/// Open `url` for progressive playback. googlevideo URLs fetch in 1 MB
/// `&range=`-chunked GETs (the CDN throttles open-ended GETs to ~27 KB/s
/// while the query-param form runs at ~2.4 MB/s); other hosts use ONE
/// streaming GET pumped into the shared buffer in 64 KB chunks. Either way
/// `open_stream_url` waits only for the first `STREAM_INITIAL_BYTES`
/// (32 KB) so symphonia can probe the format and rodio can start, while
/// the background thread keeps filling the buffer. A fully-cached file
/// short-circuits with no network at all.
fn open_stream_url(video_id: &str, url: &str, user_agent: &str) -> Result<OpenedStream, String> {
    use std::io::Read as _;

    let buffer = std::sync::Arc::new(crate::audio::StreamBuffer::new());

    // Replay from the complete on-disk cache when we already have the full
    // file: push it all, finish, and hand the decoder an ordinary cursor.
    let cache_path = cached_audio_path(video_id, url);
    if let Ok(meta) = std::fs::metadata(&cache_path) {
        if meta.len() > 0 {
            // LRU: mark this track as recently used.
            touch_cache_file(&cache_path);
            let bytes = std::fs::read(&cache_path)
                .map_err(|e| format!("cache read failed: {e}"))?;
            buffer.push(bytes);
            buffer.finish();
            let total = buffer.final_len().unwrap_or(0) as u64;
            let decoder = decoder_over(buffer.clone(), Some(total))?;
            return Ok(OpenedStream {
                decoder: Box::new(decoder),
                abort: crate::audio::StreamAbortHandle::new(buffer),
            });
        }
    }

    // googlevideo URLs are fetched in 1 MB `&range=` chunks (open-ended
    // GETs on the CDN are throttled to ~27 KB/s; the query-param form runs
    // at ~2.4 MB/s). Other hosts use ONE open-ended GET with the body
    // pumped straight into the buffer.
    let agent = stream_agent(user_agent);
    if is_googlevideo_url(url) {
        return open_stream_url_chunked(video_id, url, &agent, buffer, cache_path);
    }

    let response = call_get_with_403_backoff(&agent, url)?;
    let total = response.body().content_length();
    let (_, body) = response.into_parts();
    let mut reader = body.into_reader();

    // Initial chunk: the first 32 KB off the open connection — enough for
    // the format probe plus a few seconds of audio.
    let mut initial = Vec::with_capacity(crate::audio::STREAM_INITIAL_BYTES);
    // 64 KB reads: lets Decoder::new parse past a progressive MP4's `moov`
    // atom (and its video frames) in fewer read wakeups.
    let mut chunk = vec![0u8; 64 * 1024];
    while initial.len() < crate::audio::STREAM_INITIAL_BYTES {
        let n = reader
            .read(&mut chunk)
            .map_err(|e| format!("stream read failed: {e}"))?;
        if n == 0 {
            break;
        }
        initial.extend_from_slice(&chunk[..n]);
    }
    if initial.is_empty() {
        return Err("stream was empty".to_owned());
    }
    let received = initial.len() as u64;
    buffer.push(initial);

    // Pump the rest from the same open response: 64 KB reads into the
    // shared buffer (each push notifies the condvar, waking the decoder).
    // A per-read timeout bounds a stalled connection, and an abort (track
    // switch) stops the pump and drops the connection early.
    let buffer_for_pump = buffer.clone();
    let cache_path_for_pump = cache_path.clone();
    std::thread::spawn(move || {
        let mut received = received;
        let mut complete = false;
        loop {
            if buffer_for_pump.is_aborted() {
                break;
            }
            match reader.read(&mut chunk) {
                Ok(0) => {
                    complete = true;
                    break;
                }
                Ok(n) => {
                    received += n as u64;
                    buffer_for_pump.push(chunk[..n].to_vec());
                    if total.is_some_and(|t| received >= t) {
                        complete = true;
                        break;
                    }
                }
                Err(_) => break, // stall/transport error: decoder stalls too
            }
        }
        buffer_for_pump.finish();
        // Persist only a fully-received, non-aborted stream.
        if complete && !buffer_for_pump.is_aborted() {
            if let Err(e) = std::fs::write(&cache_path_for_pump, buffer_for_pump.snapshot()) {
                eprintln!("stream: cache write failed: {e}");
            } else {
                enforce_stream_cache_limit(&[cache_path_for_pump.clone()]);
            }
        }
    });

    let decoder = decoder_over(buffer.clone(), total)?;
    Ok(OpenedStream {
        decoder: Box::new(decoder),
        abort: crate::audio::StreamAbortHandle::new(buffer),
    })
}

/// googlevideo-specific open: fetch the initial probe bytes, then fill the
/// rest of the buffer with up to 3 PARALLEL `&range=`-chunked GETs pulling
/// sequential chunk indices from a shared `AtomicU64` cursor (parallel
/// workers multiply throughput; the cursor guarantees each chunk is fetched
/// exactly once). Workers write into the shared buffer via `push_at`, which
/// accepts out-of-order chunks; `total` (`clen`) is known up front for
/// googlevideo URLs, so chunk boundaries are computed from absolute offsets
/// and no worker depends on another's progress. Any abort (track switch) or
/// error retires the workers; the last one out finishes the buffer and, on
/// a fully-received stream, persists the cache. All workers share the ONE
/// pooled `ureq::Agent` (keep-alive), so the parallel connections reuse
/// TLS sessions instead of re-handshaking.
fn open_stream_url_chunked(
    _video_id: &str,
    url: &str,
    agent: &ureq::Agent,
    buffer: std::sync::Arc<crate::audio::StreamBuffer>,
    cache_path: std::path::PathBuf,
) -> Result<OpenedStream, String> {
    use std::io::Read as _;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};

    let total = url_clen(url);

    // Initial 128 KB burst for the format probe plus enough audio that
    // playback starts immediately (see `STREAM_INITIAL_BYTES`). Smaller
    // than the background chunks so startup never waits on a full 1.5 MB.
    const INITIAL_CHUNK: u64 = crate::audio::STREAM_INITIAL_BYTES as u64;
    let first_end = INITIAL_CHUNK.min(total.unwrap_or(INITIAL_CHUNK)).saturating_sub(1);
    let mut initial = Vec::new();
    let first_url = url_with_range(url, 0, first_end);
    call_get_with_403_backoff(agent, &first_url)?
        .body_mut()
        .as_reader()
        .read_to_end(&mut initial)
        .map_err(|e| format!("stream read failed: {e}"))?;
    if initial.is_empty() {
        return Err("stream was empty".to_owned());
    }
    let received = initial.len() as u64;
    buffer.push(initial);

    // Unknown total: parallel chunk boundaries can't be precomputed, so a
    // single adaptive-chunk sequential pump fills the rest (chunk size
    // scaled up below — round trips are cheap relative to streaming).
    let Some(total) = total else {
        spawn_sequential_pump(url.to_owned(), agent.clone(), buffer.clone(), cache_path, received);
        let decoder = decoder_over(buffer.clone(), None)?;
        return Ok(OpenedStream {
            decoder: Box::new(decoder),
            abort: crate::audio::StreamAbortHandle::new(buffer),
        });
    };

    if received >= total {
        buffer.finish();
        if let Err(e) = std::fs::write(&cache_path, buffer.snapshot()) {
            eprintln!("stream: cache write failed: {e}");
        }
        let decoder = decoder_over(buffer.clone(), Some(total))?;
        return Ok(OpenedStream {
            decoder: Box::new(decoder),
            abort: crate::audio::StreamAbortHandle::new(buffer),
        });
    }

    // Chunk N starts at BURST + N * CHUNK (absolute offsets — every worker
    // can compute its chunk independently). The startup burst covered
    // [0, received); chunks before that offset are already buffered.
    let cursor = std::sync::Arc::new(AtomicU64::new(0));
    let done = std::sync::Arc::new(AtomicU64::new(0));
    let failed = std::sync::Arc::new(AtomicBool::new(false));
    let first_chunk_start = received;
    let chunk_count = total.saturating_sub(first_chunk_start).div_ceil(ADAPTIVE_CHUNK);
    let url = std::sync::Arc::new(url.to_owned());
    let retired = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let completed_bytes = std::sync::Arc::new(AtomicU64::new(0));

    for _worker in 0..PARALLEL_RANGE_WORKERS {
        let cursor = cursor.clone();
        let done = done.clone();
        let failed = failed.clone();
        let buffer = buffer.clone();
        let url = url.clone();
        let agent = agent.clone();
        let cache_path = cache_path.clone();
        let completed_bytes = completed_bytes.clone();
        let retired = retired.clone();
        std::thread::spawn(move || {
            loop {
                if buffer.is_aborted() || failed.load(AtomicOrdering::Relaxed) {
                    break;
                }
                let index = cursor.fetch_add(1, AtomicOrdering::Relaxed);
                if index >= chunk_count {
                    break; // every chunk claimed by some worker
                }
                let offset = first_chunk_start + index * ADAPTIVE_CHUNK;
                let end = (offset + ADAPTIVE_CHUNK - 1).min(total - 1);
                let chunk_url = url_with_range(&url, offset, end);
                let want = (end - offset + 1) as usize;
                let mut chunk_ok = None;
                for attempt in 0..5u32 {
                    if buffer.is_aborted() || failed.load(AtomicOrdering::Relaxed) {
                        break;
                    }
                    if attempt > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(150));
                    }
                    if let Ok(mut res) = agent.get(&chunk_url).call() {
                        let mut body = Vec::with_capacity(want);
                        if let Ok(n) = res.body_mut().as_reader().read_to_end(&mut body) {
                            chunk_ok = Some((n, body));
                            break;
                        }
                    }
                }
                match chunk_ok {
                    Some((n, body)) if n == want => {
                        buffer.push_at(offset as usize, body);
                        completed_bytes.fetch_add(n as u64, AtomicOrdering::Relaxed);
                        let d = done.fetch_add(1, AtomicOrdering::Relaxed) + 1;
                        if d == chunk_count {
                            // Last chunk received: finish + persist cache.
                            buffer.finish();
                            if !buffer.is_aborted() {
                                if let Err(e) =
                                    std::fs::write(&cache_path, buffer.snapshot())
                                {
                                    eprintln!("stream: cache write failed: {e}");
                                } else {
                                    enforce_stream_cache_limit(&[cache_path.clone()]);
                                }
                            }
                        }
                    }
                    // Short/empty chunk or retries exhausted: any failed
                    // chunk retires every worker (decoder stalls too) —
                    // but only a fully-received stream persists to cache.
                    _ => {
                        failed.store(true, AtomicOrdering::Relaxed);
                        break;
                    }
                }
            }
            // Retire path: if every worker is out and the last chunk never
            // arrived, finish the buffer so blocked readers get EOF.
            let d = done.load(AtomicOrdering::Relaxed);
            let retired = retired.fetch_add(1, AtomicOrdering::Relaxed) + 1;
            if retired as u64 == PARALLEL_RANGE_WORKERS as u64
                && d < chunk_count
                && !failed.load(AtomicOrdering::Relaxed)
            {
                // Impossible under normal operation (chunks were all
                // claimed); defensive EOF so readers never hang.
                buffer.finish();
            }
        });
    }

    let decoder = decoder_over(buffer.clone(), Some(total))?;
    Ok(OpenedStream {
        decoder: Box::new(decoder),
        abort: crate::audio::StreamAbortHandle::new(buffer),
    })
}

/// Parallel worker count for googlevideo `&range=` streaming: 3 concurrent
/// GETs saturate available bandwidth without tripping YouTube's 403 rate
/// limits (the pooled agent reuses connections across workers).
const PARALLEL_RANGE_WORKERS: usize = 3;

/// Adaptive background chunk size for `&range=` streaming: after the 128 KB
/// startup burst, chunks scale up from the old 512 KB to 1.5 MB per request
/// to cut HTTP round-trip overhead and keep the pipe saturated.
const ADAPTIVE_CHUNK: u64 = 1536 * 1024;

/// Sequential fallback pump for streams with unknown total length: one
/// adaptive (1.5 MB) `&range=` GET per chunk into the shared buffer. Kept
/// as its own function so the parallel path above stays readable.
fn spawn_sequential_pump(
    url: String,
    agent: ureq::Agent,
    buffer: std::sync::Arc<crate::audio::StreamBuffer>,
    cache_path: std::path::PathBuf,
    received: u64,
) {
    use std::io::Read as _;
    std::thread::spawn(move || {
        let mut offset = received;
        let mut complete = false;
        loop {
            if buffer.is_aborted() {
                break;
            }
            let end = offset + ADAPTIVE_CHUNK - 1;
            let chunk_url = url_with_range(&url, offset, end);
            let want = ADAPTIVE_CHUNK as usize;
            let mut chunk_ok = None;
            for attempt in 0..5 {
                if buffer.is_aborted() {
                    break;
                }
                if attempt > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(150));
                }
                if let Ok(mut res) = agent.get(&chunk_url).call() {
                    let mut body = Vec::with_capacity(want);
                    if let Ok(n) = res.body_mut().as_reader().read_to_end(&mut body) {
                        chunk_ok = Some((n, body));
                        break;
                    }
                }
            }
            match chunk_ok {
                Some((0, _)) => {
                    complete = true;
                    break;
                }
                Some((n, body)) => {
                    buffer.push_at(offset as usize, body);
                    offset += n as u64;
                    if n < want {
                        // Short chunk: treat as end-of-stream.
                        complete = true;
                        break;
                    }
                }
                None => break, // retries exhausted: decoder stalls too
            }
        }
        buffer.finish();
        // Persist only a fully-received, non-aborted stream.
        if complete && !buffer.is_aborted() {
            if let Err(e) = std::fs::write(&cache_path, buffer.snapshot()) {
                eprintln!("stream: cache write failed: {e}");
            } else {
                enforce_stream_cache_limit(&[cache_path.clone()]);
            }
        }
    });
}

/// Perform an initial stream GET, retrying briefly on HTTP 403 because
/// YouTube's CDN occasionally rejects freshly-signed URLs for a moment.
fn call_get_with_403_backoff(
    agent: &ureq::Agent,
    url: &str,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let delays_ms = [400u64, 800];
    for (attempt, delay) in std::iter::once(0).chain(delays_ms.iter().copied()).enumerate() {
        if delay > 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay));
        }
        match agent.get(url).call() {
            Ok(resp) => return Ok(resp),
            Err(ureq::Error::StatusCode(403)) if attempt < delays_ms.len() => continue,
            Err(ureq::Error::StatusCode(code)) => {
                return Err(format!("stream fetch failed: HTTP {code}"));
            }
            Err(e) => return Err(format!("stream fetch failed: {e}")),
        }
    }
    unreachable!()
}

/// Append `range={start}-{end}` to a googlevideo URL as a query parameter
/// (NOT the HTTP `Range:` header — YouTube's CDN honors the query form at
/// full speed and throttles header-form requests). Uses `&range=` when the
/// URL already has a query string, `?range=` when it doesn't.
fn url_with_range(url: &str, start: u64, end: u64) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}range={start}-{end}")
}

/// Extract the total stream size from a googlevideo URL's `clen=<bytes>`
/// query parameter, if present. Caps chunked fetches and marks exact EOF.
fn url_clen(url: &str) -> Option<u64> {
    let query = url.split('?').nth(1)?;
    for pair in query.split('&') {
        let mut parts = pair.splitn(2, '=');
        if parts.next() == Some("clen") {
            return parts.next()?.trim().parse::<u64>().ok();
        }
    }
    None
}

/// True when this URL points at YouTube's CDN and should use the chunked
/// `&range=` fetch strategy.
fn is_googlevideo_url(url: &str) -> bool {
    url.contains("googlevideo.com")
}

/// True when this video's complete audio already sits in the on-disk stream
/// cache, so a play can start with zero network AND zero yt-dlp work.
pub fn has_cached_audio(video_id: &str) -> bool {
    for ext in ["m4a", "webm"] {
        let path = stream_cache_dir().join(format!("{video_id}.{ext}"));
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.len() > 0 {
                return true;
            }
        }
    }
    false
}

/// Pre-buffer the next track's full audio into the on-disk stream cache so
/// pressing `Next ⏭` (or auto-advancing) consumes a complete local file via
/// `open_stream_url`'s cache short-circuit — no yt-dlp wait, no network wait.
/// Blocks: background threads only. Returns the cached byte count, or skips
/// instantly when the audio is already cached.
pub fn prewarm_stream_audio(
    cmd: &CommandTemplate,
    video_id: &str,
) -> Result<u64, String> {
    if has_cached_audio(video_id) {
        return Ok(0);
    }
    let resolved = resolve_stream_url(cmd, video_id)?;
    download_to_cache(video_id, &resolved)
}

/// Download a resolved stream fully into the on-disk cache. googlevideo URLs
/// fetch in adaptive (1.5 MB) `&range=` chunks (same strategy as playback);
/// other hosts use one streaming GET. Bytes land in a `.part` file and are
/// renamed into place only when complete, so a partial download can never be
/// mistaken for a full cached track.
fn download_to_cache(video_id: &str, resolved: &ResolvedStream) -> Result<u64, String> {
    use std::io::{Read as _, Write as _};

    let cache_path = cached_audio_path(video_id, &resolved.url);
    let agent = stream_agent(&resolved.user_agent);
    let total = url_clen(&resolved.url);
    let part_path = cache_path.with_extension("part");
    let mut file = std::fs::File::create(&part_path)
        .map_err(|e| format!("cache prewarm create failed: {e}"))?;
    let mut received: u64 = 0;

    if is_googlevideo_url(&resolved.url) {
        let mut offset: u64 = 0;
        loop {
            if let Some(t) = total {
                if offset >= t {
                    break;
                }
            }
            let end = offset + ADAPTIVE_CHUNK - 1;
            let end = total.map(|t| end.min(t - 1)).unwrap_or(end);
            let chunk_url = url_with_range(&resolved.url, offset, end);
            let want = (end - offset + 1) as usize;
            let mut chunk_ok = None;
            for attempt in 0..3 {
                if attempt > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
                if let Ok(mut res) = agent.get(&chunk_url).call() {
                    let mut body = Vec::with_capacity(want);
                    if let Ok(n) = res.body_mut().as_reader().read_to_end(&mut body) {
                        chunk_ok = Some((n, body));
                        break;
                    }
                }
            }
            match chunk_ok {
                Some((0, _)) => break,
                Some((n, body)) => {
                    file.write_all(&body)
                        .map_err(|e| format!("cache prewarm write failed: {e}"))?;
                    offset += n as u64;
                    received += n as u64;
                    if total.is_some_and(|t| offset >= t) || n < want {
                        break;
                    }
                }
                None => break,
            }
        }
    } else {
        let response = call_get_with_403_backoff(&agent, &resolved.url)?;
        let mut reader = response.into_body().into_reader();
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    file.write_all(&chunk[..n])
                        .map_err(|e| format!("cache prewarm write failed: {e}"))?;
                    received += n as u64;
                }
                Err(_) => break,
            }
        }
    }
    drop(file);

    if received == 0 {
        let _ = std::fs::remove_file(&part_path);
        return Err("prewarm: stream was empty".to_owned());
    }
    if let Some(t) = total {
        if received < t {
            // Incomplete: drop the partial file (playback will stream live).
            let _ = std::fs::remove_file(&part_path);
            return Err(format!(
                "prewarm: incomplete download ({received}/{t} bytes)"
            ));
        }
    }
    std::fs::rename(&part_path, &cache_path)
        .map_err(|e| format!("cache prewarm rename failed: {e}"))?;
    enforce_stream_cache_limit(&[cache_path.clone()]);
    Ok(received)
}

/// Build the rodio decoder over a shared stream buffer. The stream is
/// marked non-seekable first: rodio's `with_byte_len` implicitly sets
/// `is_seekable = true`, and a seekable source makes symphonia's isomp4
/// `try_new` scan every top-level atom to EOF (skipping all moof/mdat
/// fragment pairs through `ignore_bytes`), which blocks `Decoder::new`
/// until the whole file has downloaded. Non-seekable, `try_new` stops at
/// the first moof+mdat pair so playback starts after the initial chunk
/// while the background thread keeps filling the buffer. If the
/// non-seekable init fails on a particular container (e.g. an MP4 whose
/// first fragment's sample table references data before the first moof,
/// or a WebM variant), fall back to the seekable byte-len build so the
/// track still plays. On success the buffer's probe guard is disarmed —
/// the format was identified.
fn decoder_over(
    buffer: std::sync::Arc<crate::audio::StreamBuffer>,
    total: Option<u64>,
) -> Result<rodio::Decoder<crate::audio::StreamCursor>, String> {
    let len = total.unwrap_or(u64::MAX);
    let cursor = crate::audio::StreamCursor::new(buffer.clone(), len);
    let builder = rodio::Decoder::builder()
        .with_data(cursor)
        .with_seekable(false);
    let decoder = match builder.build() {
        Ok(d) => d,
        Err(e) => {
            // Fallback: some containers need random access during init.
            // Rebuild from scratch — the failed decoder aborted its cursor
            // state, but the shared buffer is untouched and reusable.
            // Note: with_byte_len flips seekable on; the explicit
            // with_seekable(true) documents intent. Unknown-length streams
            // fall back to seekable-without-length instead of failing.
            let mut fb = rodio::Decoder::builder()
                .with_data(crate::audio::StreamCursor::new(buffer.clone(), len))
                .with_seekable(true);
            if let Some(t) = total {
                fb = fb.with_byte_len(t);
            }
            match fb.build() {
                Ok(d) => d,
                Err(e2) => {
                    buffer.abort();
                    return Err(format!(
                        "cannot decode online stream: progressive: {e}; seekable: {e2}"
                    ));
                }
            }
        }
    };
    // Format identified: reads during playback are normal consumption, not
    // probing, so the probe-size limit no longer applies.
    buffer.finish_probe();
    Ok(decoder)
}

/// yt-dlp fallback for when the InnerTube HTTP request fails: prefer the
/// YouTube Music track search (`ytmsearch10:`, songs-only) when the
/// installed build supports it, else plain `ytsearch12:` (full regional
/// variety). Blocks — background thread only.
pub fn search(cmd: &CommandTemplate, query: &str, _limit: u32) -> Result<Vec<Vec<OnlineTrack>>, String> {
    const PAGE_SIZE: usize = 15;
    let print_fmt = "%(id)s	%(title)s	%(channel,uploader|Unknown Artist)s	%(duration)s";
    let flat_flags = [
        "--flat-playlist",
        "--no-playlist",
        "--skip-download",
        "--no-warnings",
        "--quiet",
        "--ignore-errors",
        "--encoding",
        "utf-8",
        "--playlist-end",
        "45",
        "--print",
        print_fmt,
    ];
    // 1. YouTube Music track search (when the extractor exists); drop
    // anything over 15 minutes (mixes/compilations).
    let ytm_url = format!("ytmsearch45:{query}");
    if let Ok(stdout) = run_flat_search(cmd, &[&flat_flags[..], &[&ytm_url]].concat()) {
        let mut tracks = finish_search_ex(&convert_print_lines(&stdout), query, false);
        tracks.retain(|t| t.duration_secs > 0 && t.duration_secs <= 900);
        if !tracks.is_empty() {
            return Ok(split_pages(tracks, PAGE_SIZE));
        }
    }
    // 2. Plain YouTube search; the non-song filter trims clips/loops.
    let yt_url = format!("ytsearch45:{query}");
    if let Ok(stdout) = run_flat_search(cmd, &[&flat_flags[..], &[&yt_url]].concat()) {
        let mut tracks = finish_search_ex(&convert_print_lines(&stdout), query, true);
        tracks.retain(|t| t.duration_secs <= 900);
        if !tracks.is_empty() {
            return Ok(split_pages(tracks, PAGE_SIZE));
        }
    }
    Err("No online results found".to_owned())
}

/// Split a flat track list into `size`-track pages.
fn split_pages(tracks: Vec<OnlineTrack>, size: usize) -> Vec<Vec<OnlineTrack>> {
    tracks.chunks(size).map(|c| c.to_vec()).collect()
}

/// Reassemble yt-dlp `--print` tab-separated lines into the JSON-object
/// shape `parse_search_lines` expects, so both command modes share one
/// parser. Missing fields become empty strings.
fn convert_print_lines(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split('\t');
        let id = parts.next().unwrap_or("").trim();
        if id == "NA" || id.len() != 11 {
            continue;
        }
        let title = parts.next().unwrap_or("").trim();
        let artist = parts.next().unwrap_or("").trim();
        let duration = parts.next().unwrap_or("").trim();
        let duration_secs: f64 = duration.parse().unwrap_or(0.0);
        let object = serde_json::json!({
            "id": id,
            "title": title,
            "artist": artist,
            "duration": if duration_secs > 0.0 {
                serde_json::json!(duration_secs.round() as u64)
            } else {
                serde_json::Value::Null
            },
        });
        out.push_str(&object.to_string());
        out.push('\n');
    }
    out
}

/// Extra yt-dlp flags that steer YouTube to non-web player clients so the
/// "Sign in to confirm you're not a bot" gate doesn't trigger on plain
/// stream extraction. Applied to download calls.
/// Download-path fallback: the plain android player client.
const CLIENT_ARGS_ANDROID: &str = "youtube:player_client=android";
/// Download-path fallback: cookie-free clients that don't trigger the web
/// "Sign in to confirm you're not a bot" gate.
const CLIENT_ARGS_PRIMARY: &str = "youtube:player_client=android_vr,web";
/// Broadest format chain: prefer m4a audio, then any best-audio, then any
/// best stream — yt-dlp always resolves something available instead of
/// failing with "Requested format is not available".
const FORMAT_BESTAUDIO_M4A: &str = "bestaudio[ext=m4a]/bestaudio/best";
/// Audio-only, non-HLS chain (no `/best`, which matches muxed/HLS rows):
/// used for the mweb fast path, whose muxed matches are HLS manifests the
/// progressive pipeline cannot decode.
const FORMAT_AUDIO_ONLY_NON_HLS: &str =
    "bestaudio[ext=m4a][protocol!=m3u8_native][protocol!=m3u8]/bestaudio[protocol!=m3u8_native][protocol!=m3u8]";

/// True when a resolved URL is an HLS manifest (unplayable by the
/// progressive pipeline): `.m3u8` files or YouTube's manifest host.
fn is_hls_stream_url(url: &str) -> bool {
    url.contains(".m3u8") || url.contains("manifest.googlevideo.com")
}
/// Fallback format: pure bestaudio/best (some clients expose no formats
/// the strict chain can match).
const FORMAT_BESTAUDIO: &str = "bestaudio/best";

/// Locate the bundled QuickJS runtime (`qjs.exe`): next to the running
/// executable first, then the current working directory. QuickJS cold-starts
/// in a few ms, which matters because every stream-URL resolve spawns a
/// fresh JS challenge process. Requires QuickJS-NG >= 0.12.0 (older builds
/// solve challenges in minutes); the bundled build is checked at startup
/// by callers.
pub fn find_quickjs_runtime() -> Option<std::path::PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("qjs.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for candidate in [
        std::path::PathBuf::from("qjs.exe"),
        std::path::PathBuf::from("dist/Sonora/qjs.exe"),
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("qjs.exe"),
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("dist/Sonora/qjs.exe"),
    ] {
        if candidate.is_file() {
            return Some(resolve_absolute(candidate));
        }
    }
    None
}

/// The `--js-runtimes` flags pinning the bundled QuickJS runtime. yt-dlp's
/// own runtime auto-detection prefers other JS runtimes over quickjs when
/// both are installed globally, so selecting quickjs requires
/// `--no-js-runtimes` first (which disables the automatic PATH search)
/// followed by an explicit `quickjs:<path>` entry.
fn js_runtime_args() -> Vec<String> {
    match find_quickjs_runtime() {
        Some(qjs) => vec![
            "--no-js-runtimes".to_owned(),
            "--js-runtimes".to_owned(),
            format!("quickjs:{}", qjs.display()),
        ],
        None => Vec::new(),
    }
}

/// Common yt-dlp argument prefix applied to EVERY invocation: force IPv4
/// (`-4`), and the bundled QuickJS runtime when available.
fn common_ytdlp_args() -> Vec<String> {
    let mut args = vec!["-4".to_owned()];
    args.extend(js_runtime_args());
    // Parallel fragment downloads (4 concurrent HTTP range requests per
    // video) so native HLS/DASH formats download at full bandwidth.
    args.push("--concurrent-fragments".to_owned());
    args.push("4".to_owned());
    args
}

/// Warm up the yt-dlp binary: run `--version` once so Windows' loader and
/// Defender's scan cache see the (multi-MB) executable before the user's
/// first real extraction, cutting the cold-start seconds off that first
/// Play click. Cheap one-off call; call from a background thread.
pub fn warm_up(cmd: &CommandTemplate) {
    let _ = cmd.command().arg("--version").output();
}

/// Locate a `cookies.txt` file: next to the running executable, or in the
/// app config folder. Users signed into YouTube can drop an exported
/// Netscape-format cookies file there for gated videos. None = no file.
fn find_cookies_file() -> Option<std::path::PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("cookies.txt");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let config = std::env::var("APPDATA")
        .map(|base| std::path::PathBuf::from(base).join("rustify-player").join("cookies.txt"))
        .unwrap_or_else(|_| std::path::PathBuf::from("cookies.txt"));
    if config.is_file() {
        return Some(config);
    }
    None
}

/// Human-readable failure message (no raw yt-dlp GitHub issue URLs).
fn clean_stream_error(stderr_first_line: &str) -> String {
    let lower = stderr_first_line.to_lowercase();
    if lower.contains("sign in to confirm") || lower.contains("bot") {
        "Playback blocked by YouTube's bot check. Play the track again, or place a cookies.txt file next to Sonora's executable (export from a signed-in browser) to use your YouTube session.".to_owned()
    } else if lower.contains("could not copy") && lower.contains("cookie") {
        "Could not read browser cookies (browser is running). Play the track again, or place a cookies.txt file next to Sonora's executable.".to_owned()
    } else if lower.contains("unable to download") || lower.contains("http error") {
        "Network error while fetching the audio stream. Check your connection and try again.".to_owned()
    } else {
        stderr_first_line.to_owned()
    }
}


/// Shared registry of stream-URL prefetches keyed by video id. Every
/// consumer (search top-hit prefetch, queue next-track prefetch, the play
/// path itself) goes through the same map, so a URL that is currently being
/// resolved is awaited on the condvar instead of spawning a duplicate
/// yt-dlp.exe process.
#[derive(Clone)]
pub struct PrefetchCache {
    inner: std::sync::Arc<PrefetchShared>,
}

struct PrefetchShared {
    states: std::sync::Mutex<std::collections::HashMap<String, PrefetchState>>,
    signal: std::sync::Condvar,
}

/// Lifecycle of one prefetch entry.
pub enum PrefetchState {
    /// A resolve is running; waiters block on the condvar.
    InFlight,
    /// Finished: the resolve outcome and the moment it landed.
    Ready(Result<ResolvedStream, String>, std::time::Instant),
}

/// How long a Ready URL is reused before being re-resolved (YouTube signed
/// URLs expire after ~6h; refresh at 4h to stay safe).
const PREFETCH_FRESH: std::time::Duration = std::time::Duration::from_secs(4 * 3600);
/// Entry cap: evict the oldest Ready entries beyond this.
const MAX_PREFETCH_ENTRIES: usize = 128;

impl PrefetchCache {
    pub fn new() -> Self {
        Self {
            inner: std::sync::Arc::new(PrefetchShared {
                states: std::sync::Mutex::new(std::collections::HashMap::new()),
                signal: std::sync::Condvar::new(),
            }),
        }
    }

    /// Spawn a background `resolve_stream_url` for `video_id` unless a
    /// fresh Ready result is already cached or a resolve is in flight.
    /// Repeated calls (search prefetch, queue prefetch) are free.
    pub fn start(&self, cmd: &CommandTemplate, video_id: &str) {
        let mut states = self.inner.states.lock().unwrap();
        let skip = match states.get(video_id) {
            Some(PrefetchState::Ready(Ok(_), at)) => at.elapsed() < PREFETCH_FRESH,
            Some(PrefetchState::InFlight) => true,
            _ => false,
        };
        if skip {
            return;
        }
        if states.len() >= MAX_PREFETCH_ENTRIES {
            if let Some(oldest) = states
                .iter()
                .min_by_key(|(_, s)| match s {
                    PrefetchState::Ready(_, at) => *at,
                    PrefetchState::InFlight => std::time::Instant::now(),
                })
                .map(|(k, _)| k.clone())
            {
                states.remove(&oldest);
            }
        }
        self.spawn_worker(states, cmd, video_id);
    }

    /// Mark an entry InFlight and launch its worker thread. Caller holds
    /// the states lock. `fallback` selects the resolve flavor: `false` is
    /// the normal attempt list (mweb first), `true` skips the fast client
    /// (used after an mweb URL failed at open/decode time).
    fn spawn_worker_ex(
        &self,
        mut states: std::sync::MutexGuard<'_, std::collections::HashMap<String, PrefetchState>>,
        cmd: &CommandTemplate,
        video_id: &str,
        fallback: bool,
    ) {
        states.insert(video_id.to_owned(), PrefetchState::InFlight);
        let shared = self.inner.clone();
        let cmd = cmd.clone();
        let id = video_id.to_owned();
        std::thread::spawn(move || {
            let result = if fallback {
                resolve_fallback(&cmd, &id)
            } else {
                resolve_stream_url(&cmd, &id)
            };
            let mut states = shared.states.lock().unwrap();
            states.insert(id, PrefetchState::Ready(result, std::time::Instant::now()));
            shared.signal.notify_all();
        });
    }

    /// Mark an entry InFlight and launch its worker thread. Caller holds
    /// the states lock.
    fn spawn_worker(
        &self,
        states: std::sync::MutexGuard<'_, std::collections::HashMap<String, PrefetchState>>,
        cmd: &CommandTemplate,
        video_id: &str,
    ) {
        self.spawn_worker_ex(states, cmd, video_id, false);
    }

    /// Resolve `video_id`'s stream URL, reusing any in-flight prefetch:
    /// blocks on the condvar until that worker lands its result (or
    /// `timeout` elapses). Spawns a fresh worker when nothing is registered.
    pub fn resolve(
        &self,
        cmd: &CommandTemplate,
        video_id: &str,
        timeout: std::time::Duration,
    ) -> Result<ResolvedStream, String> {
        let deadline = std::time::Instant::now() + timeout;
        let mut states = self.inner.states.lock().unwrap();
        loop {
            enum Step {
                Return(Result<ResolvedStream, String>),
                Wait,
                Spawn,
            }
            let step = match states.get(video_id) {
                Some(PrefetchState::Ready(result, _)) => Step::Return(result.clone()),
                Some(PrefetchState::InFlight) => Step::Wait,
                None => Step::Spawn,
            };
            match step {
                Step::Return(result) => return result,
                // Hand the guard to the spawner; it re-locks nothing (the
                // worker re-locks on its own) and we re-lock after waiting.
                Step::Spawn => {
                    self.spawn_worker(states, cmd, video_id);
                    states = self.inner.states.lock().unwrap();
                }
                Step::Wait => {}
            }
            let remaining = deadline
                .saturating_duration_since(std::time::Instant::now());
            let (next, wait) = self
                .inner
                .signal
                .wait_timeout(states, remaining)
                .unwrap();
            states = next;
            if wait.timed_out() {
                return Err("stream URL resolution timed out".to_owned());
            }
        }
    }

    /// Fresh, already-resolved stream without blocking: `None` when nothing
    /// (or nothing fresh) is cached. Used by the play path for instant
    /// replay before falling back to `resolve`.
    pub fn peek_fresh(&self, video_id: &str) -> Option<ResolvedStream> {
        let states = self.inner.states.lock().unwrap();
        match states.get(video_id) {
            Some(PrefetchState::Ready(Ok(stream), at)) if at.elapsed() < PREFETCH_FRESH => {
                Some(stream.clone())
            }
            _ => None,
        }
    }

    /// Force a brand-new resolve for `video_id`: used when a cached/resolved
    /// stream failed to open or decode. Waits on the condvar like `resolve`;
    /// `timeout` bounds the wait.
    pub fn resolve_fallback(
        &self,
        cmd: &CommandTemplate,
        video_id: &str,
        timeout: std::time::Duration,
    ) -> Result<ResolvedStream, String> {
        self.invalidate(video_id);
        let deadline = std::time::Instant::now() + timeout;
        let mut states = self.inner.states.lock().unwrap();
        loop {
            enum Step {
                Return(Result<ResolvedStream, String>),
                Wait,
                Spawn,
            }
            let step = match states.get(video_id) {
                Some(PrefetchState::Ready(result, _)) => Step::Return(result.clone()),
                Some(PrefetchState::InFlight) => Step::Wait,
                None => Step::Spawn,
            };
            match step {
                Step::Return(result) => return result,
                Step::Spawn => {
                    self.spawn_worker_ex(states, cmd, video_id, true);
                    states = self.inner.states.lock().unwrap();
                }
                Step::Wait => {}
            }
            let remaining =
                deadline.saturating_duration_since(std::time::Instant::now());
            let (next, wait) = self
                .inner
                .signal
                .wait_timeout(states, remaining)
                .unwrap();
            states = next;
            if wait.timed_out() {
                return Err("stream URL resolution timed out".to_owned());
            }
        }
    }

    /// Record a stream that just worked at play time, refreshing its
    /// timestamp so replays take the instant path.
    pub fn refresh(&self, video_id: &str, stream: ResolvedStream) {
        let mut states = self.inner.states.lock().unwrap();
        states.insert(
            video_id.to_owned(),
            PrefetchState::Ready(Ok(stream), std::time::Instant::now()),
        );
    }

    /// Seed the cache with a stream URL saved from a previous session
    /// (playback_state.json). `age_secs` is how long ago the URL was
    /// resolved: if it is still inside the 4h freshness window, hitting
    /// Play resolves instantly with zero yt-dlp delay.
    pub fn seed(&self, video_id: &str, url: String, user_agent: String, age_secs: u64) {
        if age_secs >= PREFETCH_FRESH.as_secs() {
            return;
        }
        let mut states = self.inner.states.lock().unwrap();
        // Only seed when there is nothing newer in the cache.
        let already_fresh = matches!(
            states.get(video_id),
            Some(PrefetchState::Ready(Ok(_), at)) if at.elapsed() < PREFETCH_FRESH
        );
        if already_fresh {
            return;
        }
        // Backdate the entry's timestamp by its age so `peek_fresh`'s
        // remaining freshness reflects the saved expiry.
        let age = std::time::Duration::from_secs(age_secs);
        let at = std::time::Instant::now().checked_sub(age).unwrap_or_else(std::time::Instant::now);
        states.insert(
            video_id.to_owned(),
            PrefetchState::Ready(Ok(ResolvedStream { url, user_agent }), at),
        );
    }

    /// Drop the cached entry (its URL failed at open time, so the next
    /// resolve spawns a fresh worker).
    pub fn invalidate(&self, video_id: &str) {
        let mut states = self.inner.states.lock().unwrap();
        states.remove(video_id);
        self.inner.signal.notify_all();
    }
}

impl Default for PrefetchCache {
    fn default() -> Self {
        Self::new()
    }
}

pub fn resolve_stream_url(cmd: &CommandTemplate, video_id: &str) -> Result<ResolvedStream, String> {
    resolve_stream_url_ex(cmd, video_id, false)
}

/// Like `resolve_stream_url`, used for a fresh retry when an opened
/// stream fails at open/decode time.
pub fn resolve_fallback(cmd: &CommandTemplate, video_id: &str) -> Result<ResolvedStream, String> {
    resolve_stream_url_ex(cmd, video_id, true)
}

/// Parse one `--print "%(http_headers.User-Agent)s\t%(url)s"` output line.
/// Falls back to `DESKTOP_STREAM_UA` when yt-dlp prints `NA` or empty UA.
fn parse_resolved_stream_line(line: &str) -> Option<ResolvedStream> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (user_agent, url) = match trimmed.split_once('\t') {
        Some((raw_ua, raw_url)) => {
            let ua = raw_ua.trim();
            let resolved_ua = if ua.is_empty() || ua.eq_ignore_ascii_case("NA") {
                DESKTOP_STREAM_UA.to_owned()
            } else {
                ua.to_owned()
            };
            (resolved_ua, raw_url.trim().to_owned())
        }
        None => (DESKTOP_STREAM_UA.to_owned(), trimmed.to_owned()),
    };
    if url.is_empty() {
        return None;
    }
    Some(ResolvedStream { url, user_agent })
}

/// Resolve a video's direct stream URL via yt-dlp using the bundled
/// QuickJS runtime (`--js-runtimes quickjs:<path>`). Never uses
/// `player_client=mweb` (which returns HTTP 403 without a PO token).
/// Attempt list:
/// 1. `player_client=visionos` + QuickJS + `FORMAT_AUDIO_ONLY_NON_HLS`
///    (bypasses the `tv_samsung` ad-lock HTTP 403).
/// 2. Default clients + QuickJS + `FORMAT_AUDIO_ONLY_NON_HLS` (runs only
///    when attempt 1 fails or resolves an HLS manifest).
/// 3. Same as 2 with `cookies.txt` from disk, if present.
/// 4. Fallback `FORMAT_BESTAUDIO_M4A` (still rejecting HLS manifests).
fn resolve_stream_url_ex(
    cmd: &CommandTemplate,
    video_id: &str,
    _skip_fast_client: bool,
) -> Result<ResolvedStream, String> {
    let url = format!("https://www.youtube.com/watch?v={video_id}");
    let mut attempts: Vec<Vec<String>> = Vec::new();
    let build_attempt = |cookies: Option<&std::path::PathBuf>,
                          fmt: &str,
                          extractor_args: Option<&str>|
     -> Vec<String> {
        let mut args = vec!["-4".to_owned()];
        args.extend(js_runtime_args());
        if let Some(args_str) = extractor_args {
            args.push("--extractor-args".to_owned());
            args.push(args_str.to_owned());
        }
        args.extend([
            "-f".to_owned(),
            fmt.to_owned(),
            "--no-playlist".to_owned(),
            "--no-warnings".to_owned(),
            "--no-progress".to_owned(),
            "--quiet".to_owned(),
            "--print".to_owned(),
            "%(http_headers.User-Agent)s\t%(url)s".to_owned(),
        ]);
        if let Some(path) = cookies {
            args.push("--cookies".to_owned());
            args.push(path.display().to_string());
        }
        args.push(url.clone());
        args
    };
    // Primary: visionos client — direct progressive audio URLs, no ad-lock
    // 403. Its per-format User-Agent is propagated to the ureq fetcher.
    attempts.push(build_attempt(
        None,
        FORMAT_AUDIO_ONLY_NON_HLS,
        Some("youtube:player_client=visionos"),
    ));
    attempts.push(build_attempt(None, FORMAT_AUDIO_ONLY_NON_HLS, None));
    let cookies_path = find_cookies_file();
    if let Some(ref cookies) = cookies_path {
        attempts.push(build_attempt(Some(cookies), FORMAT_AUDIO_ONLY_NON_HLS, None));
    }
    attempts.push(build_attempt(cookies_path.as_ref(), FORMAT_BESTAUDIO_M4A, None));

    let mut last_err = String::from("unknown yt-dlp error");
    for args in &attempts {
        let mut command = cmd.command();
        for arg in args {
            command.arg(arg);
        }
        let output = command
            .output()
            .map_err(|e| format!("cannot run yt-dlp: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first_line = stderr.lines().next().unwrap_or("unknown yt-dlp error");
            last_err = clean_stream_error(first_line);
            continue;
        }
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let Some(resolved) = stdout.lines().last().and_then(parse_resolved_stream_line) else {
            last_err = "yt-dlp returned no stream URL".to_owned();
            continue;
        };
        // HLS manifests can't be played by the progressive pipeline: reject
        // them here so the next attempt runs instead of failing at open time.
        if is_hls_stream_url(&resolved.url) {
            last_err = "resolved stream is an HLS manifest".to_owned();
            continue;
        }
        return Ok(resolved);
    }
    Err(last_err)
}

/// HTTP agent for direct googlevideo downloads. IPv4-only, matching
/// `yt-dlp -4`: the resolver filters every hostname (initial host AND any
/// 302 CDN redirect hop) to V4 addresses before `TcpStream::connect`,
/// so the socket's IP family always matches the IP YouTube signed the URL
/// for and a 403 can't come from a v6/v4 mismatch. NativeTls plus a bounded
/// per-read timeout (a stalled connection errors out instead of hanging
/// forever; a slow-but-flowing stream is unaffected).
fn stream_agent(user_agent: &str) -> ureq::Agent {
    static DEFAULT_AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    let build = |ua: &str| -> ureq::Agent {
        ureq::Agent::config_builder()
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .provider(ureq::tls::TlsProvider::NativeTls)
                    .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                    .build(),
            )
            .ip_family(ureq::config::IpFamily::Ipv4Only)
            .user_agent(ua)
            .timeout_per_read(Some(std::time::Duration::from_secs(15)))
            .build()
            .into()
    };
    if user_agent == DESKTOP_STREAM_UA {
        DEFAULT_AGENT.get_or_init(|| build(DESKTOP_STREAM_UA)).clone()
    } else {
        build(user_agent)
    }
}

/// Directory of the on-disk stream cache: `%TEMP%\rustify-stream-cache`.
pub fn stream_cache_dir() -> std::path::PathBuf {
    let base = std::env::temp_dir().join("rustify-stream-cache");
    let _ = std::fs::create_dir_all(&base);
    base
}

/// Path of a video's cached audio file (extension guessed from the URL's
/// `mime` parameter; m4a is the overwhelmingly common case).
fn cached_audio_path(video_id: &str, url: &str) -> std::path::PathBuf {
    let ext = if url.contains("mime=audio%2Fwebm") || url.contains("mime=audio/webm") {
        "webm"
    } else {
        "m4a"
    };
    stream_cache_dir().join(format!("{video_id}.{ext}"))
}

/// Disk-cache size cap: when the cached-audio folder exceeds this, the
/// oldest-accessed files are deleted until it fits.
pub const MAX_STREAM_CACHE_BYTES: u64 = 500 * 1024 * 1024;

/// Enforce the disk-cache cap: delete `.m4a`/`.webm` cache files — oldest
/// last-access time first — until the folder is at or under
/// `MAX_STREAM_CACHE_BYTES`. `protect` lists absolute paths to skip
/// (files currently open for playback must not be deleted). Cache files
/// carry an LRU access timestamp in their mtime (touched on open), so
/// mtime order = least-recently-used order. Cheap; called on startup and
/// after a new track is cached.
pub fn enforce_stream_cache_limit(protect: &[std::path::PathBuf]) {
    let dir = stream_cache_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut files: Vec<(std::path::PathBuf, u64, std::time::SystemTime)> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.ends_with(".m4a") || name.ends_with(".webm")
        })
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some((
                e.path(),
                meta.len(),
                meta.accessed().or_else(|_| meta.modified()).ok()?,
            ))
        })
        .collect();
    let total: u64 = files.iter().map(|(_, len, _)| len).sum();
    if total <= MAX_STREAM_CACHE_BYTES {
        return;
    }
    // Oldest access first.
    files.sort_by_key(|(_, _, at)| *at);
    let mut remaining = total;
    for (path, len, _) in &files {
        if remaining <= MAX_STREAM_CACHE_BYTES {
            break;
        }
        if protect.iter().any(|p| p == path) {
            continue;
        }
        if std::fs::remove_file(path).is_ok() {
            remaining = remaining.saturating_sub(*len);
        }
    }
}

/// Touch a cache file's access time so the LRU eviction keeps recently
/// played tracks. Best-effort: failures are harmless (the file just ages
/// out slightly earlier).
fn touch_cache_file(path: &std::path::Path) {
    if let Ok(file) = std::fs::File::options().append(true).open(path) {
        let _ = file.set_times(std::fs::FileTimes::new().set_accessed(std::time::SystemTime::now()));
    }
}

/// Format seconds as `m:ss` (or `h:mm:ss` for long videos).
pub fn format_online_duration(secs: u32) -> String {
    let hours = secs / 3600;
    let minutes = (secs % 3600) / 60;
    let seconds = secs % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dump_json_lines() {
        let text = r#"{"id":"abc123abcd1","title":"Test Song","artists":[{"name":"Real Artist"}],"uploader":"Some Channel - Topic","channel":"Better Name","duration":213.0}
{"id":"def456abcd2","title":"Other Song","uploader":"Chan 2","duration":null,"duration_string":"3:17"}
not json
{"id":"ghi789abcd3","title":"Third","channel":"C3","duration":95.4}
{"id":"NA","title":"Junk","channel":"Nobody","duration":60}"#;
        let tracks = parse_search_lines(text);
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].id, "abc123abcd1");
        // Structured artists array beats channel/uploader.
        assert_eq!(tracks[0].channel, "Real Artist");
        assert_eq!(tracks[0].duration_secs, 213);
        // duration_string fallback when duration is null.
        assert_eq!(tracks[1].duration_secs, 197);
        // Plain channel (no Topic suffix to strip).
        assert_eq!(tracks[2].channel, "C3");
        assert_eq!(tracks[2].duration_secs, 95);
    }

    #[test]
    fn strips_topic_suffix_and_uses_creators() {
        let text = r#"{"id":"x1x2x3x4x5x","title":"T1","channel":"One Direction - Topic","duration":180}
{"id":"y1y2y3y4y5y","title":"T2","creators":[{"name":"Creator A"},"Creator B"],"duration_string":"1:02:05"}"#;
        let tracks = parse_search_lines(text);
        assert_eq!(tracks[0].channel, "One Direction");
        assert_eq!(tracks[1].channel, "Creator A, Creator B");
        assert_eq!(tracks[1].duration_secs, 3725);
    }

    #[test]
    fn converts_print_lines_to_json() {
        // Format: id, track/title, artists, duration (4 fields).
        let text = "abc123abcd1\tHello\tAdele\t296\n\ndef456abcd2\t忘情水\tNA\tNA\n";
        let tracks = parse_search_lines(&convert_print_lines(text));
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].id, "abc123abcd1");
        assert_eq!(tracks[0].channel, "Adele");
        assert_eq!(tracks[0].duration_secs, 296);
        // "NA" artist with no dash in the title -> placeholder artist.
        assert_eq!(tracks[1].title, "忘情水");
        assert_eq!(tracks[1].duration_secs, 0);
    }

    #[test]
    fn drops_invalid_video_ids() {
        // Real-world flat row junk: "NA" ids and short/wrong-length ids.
        let text = "NA\tSong A\tChan\t60\nshort\tSong B\tChan\t60\nok1ok1ok1ok\tSong C\tChan\t61";
        let tracks = parse_search_lines(&convert_print_lines(text));
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, "ok1ok1ok1ok");
    }

    #[test]
    fn strips_topic_suffix_once_preserving_cjk() {
        let text = r#"{"id":"c1c2c3c4c5c","title":"不變的愛","channel":"Edwin Siu - Topic","duration":274}
{"id":"d1d2d3d4d5d","title":"歌","channel":"泥土音樂Clay Music","duration":277}
{"id":"e1e2e3e4e5e","title":"T","channel":"DJ - Topic","duration":10}
{"id":"f1f2f3f4f5f","title":"T","channel":"NA","duration":10}"#;
        let tracks = parse_search_lines(text);
        // Single suffix strip — no over-trimming.
        assert_eq!(tracks[0].channel, "Edwin Siu");
        // CJK channel names without the suffix pass through untouched.
        assert_eq!(tracks[1].channel, "泥土音樂Clay Music");
        // Exactly one " - Topic" removed by strip_suffix.
        assert_eq!(tracks[2].channel, "DJ");
        // "NA" channel + no dash in the title -> placeholder stays.
        assert_eq!(tracks[3].channel, "Unknown artist");
    }

    #[test]
    fn artist_falls_back_to_title_dash_split() {
        // Flat rows with "Unknown Artist" but an "Artist - Song" title.
        let text = "abc123abcd1\tHuntrix - How It's Done\tUnknown Artist\tNA";
        let tracks = parse_search_lines(&convert_print_lines(text));
        assert_eq!(tracks[0].channel, "Huntrix");
        // Comma duplicates collapse to one name.
        let text2 = "abc123abcd2\tSong\tAdele, Adele\tNA";
        let tracks2 = parse_search_lines(&convert_print_lines(text2));
        assert_eq!(tracks2[0].channel, "Adele");
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_online_duration(0), "0:00");
        assert_eq!(format_online_duration(213), "3:33");
        assert_eq!(format_online_duration(3725), "1:02:05");
    }

    #[test]
    fn range_url_builder_uses_correct_separator() {
        // googlevideo URLs always carry a query string: &range= appends.
        let base = "https://rr3---sn-abc.googlevideo.com/videoplayback?ip=1.2.3.4&clen=5242880";
        assert_eq!(
            url_with_range(base, 0, 1_048_575),
            format!("{base}&range=0-1048575")
        );
        // A hypothetical query-less URL gets ?range= instead of &range=.
        let bare = "https://example.com/audio.m4a";
        assert_eq!(url_with_range(bare, 4096, 8191), format!("{bare}?range=4096-8191"));
    }

    #[test]
    fn clen_parses_and_caps_chunks() {
        let url = "https://rr3---sn-abc.googlevideo.com/videoplayback?ip=1.2.3.4&clen=5242880&mime=audio%2Fmp4";
        assert_eq!(url_clen(url), Some(5_242_880));
        assert_eq!(url_clen("https://example.com/audio.m4a"), None);
        assert_eq!(url_clen("https://example.com/audio?rate=120"), None);
        // Malformed clen is ignored rather than poisoning the stream.
        assert_eq!(url_clen("https://example.com/audio?clen=abc"), None);
        // Chunk ends never pass the clen cap.
        let total = url_clen(url).unwrap();
        let end = (1_048_576 + ADAPTIVE_CHUNK - 1).min(total - 1);
        assert_eq!(end, ADAPTIVE_CHUNK * 2 - 1);
        let last_end = (4 * ADAPTIVE_CHUNK + ADAPTIVE_CHUNK - 1).min(total - 1);
        assert_eq!(last_end, total - 1, "final chunk is clen-truncated");
    }

    #[test]
    fn googlevideo_detection() {
        assert!(is_googlevideo_url(
            "https://rr3---sn-abc.googlevideo.com/videoplayback?clen=1"
        ));
        assert!(!is_googlevideo_url("https://example.com/audio.m4a"));
        assert_eq!(ADAPTIVE_CHUNK, 1_572_864);
    }

    #[test]
    fn hls_manifest_urls_are_rejected() {
        assert!(is_hls_stream_url(
            "https://manifest.googlevideo.com/api/manifest/hls_playlist/playlist.m3u8"
        ));
        assert!(is_hls_stream_url(
            "https://rr3---sn-abc.googlevideo.com/videoplayback/id/abc/itag/91.m3u8?clen=1"
        ));
        // Progressive audio URLs pass.
        assert!(!is_hls_stream_url(
            "https://rr3---sn-abc.googlevideo.com/videoplayback?id=abc&itag=140&clen=5242880"
        ));
        // The mweb format chain must exclude /best (no muxed matches):
        // its last alternative is a filtered bestaudio, not bare best.
        assert!(
            !FORMAT_AUDIO_ONLY_NON_HLS.ends_with("/best"),
            "no bare /best alternative"
        );
        assert!(FORMAT_AUDIO_ONLY_NON_HLS.contains("protocol!=m3u8"));
    }

    #[test]
    fn parses_resolved_stream_line_with_and_without_ua() {
        let with_ua = parse_resolved_stream_line(
            "CustomUA/1.0\thttps://rr1---sn-abc.googlevideo.com/videoplayback?itag=140",
        )
        .unwrap();
        assert_eq!(with_ua.user_agent, "CustomUA/1.0");
        assert_eq!(
            with_ua.url,
            "https://rr1---sn-abc.googlevideo.com/videoplayback?itag=140"
        );

        let na_ua = parse_resolved_stream_line(
            "NA\thttps://rr1---sn-abc.googlevideo.com/videoplayback?itag=140",
        )
        .unwrap();
        assert_eq!(na_ua.user_agent, DESKTOP_STREAM_UA);
    }

    #[test]
    #[ignore = "requires live YouTube network access"]
    fn verify_real_youtube_stream_decode() {
        let (cmd, _) = locate_ytdlp().expect("yt-dlp.exe must be present");
        for video_id in ["dQw4w9WgXcQ", "Y1xs_xPb46M"] {
            let _ = std::fs::remove_file(stream_cache_dir().join(format!("{video_id}.m4a")));
            let _ = std::fs::remove_file(stream_cache_dir().join(format!("{video_id}.webm")));
            let resolved = resolve_stream_url(&cmd, video_id)
                .unwrap_or_else(|e| panic!("resolve_stream_url({video_id}) failed: {e}"));
            assert!(
                !is_hls_stream_url(&resolved.url),
                "resolved URL must not be HLS: {}",
                resolved.url
            );
            let opened = open_stream_url_pub(video_id, &resolved.url, &resolved.user_agent)
                .unwrap_or_else(|e| panic!("open_stream_url_pub({video_id}) failed: {e}"));
            use rodio::Source as _;
            let decoder = opened.decoder;
            let ch = decoder.channels();
            let sr = decoder.sample_rate();
            let dur = decoder.total_duration();
            let samples: Vec<f32> = decoder.take(1024).collect();
            eprintln!(
                "{video_id}: decoded stream: channels={ch}, sample_rate={sr}, dur={dur:?}, samples={}",
                samples.len()
            );
            opened.abort.abort();
            assert!(ch.get() > 0 && sr.get() > 0, "valid audio format for {video_id}");
            assert!(
                !samples.is_empty(),
                "Symphonia decoder should yield audio samples for {video_id}"
            );
        }
    }
}

#[cfg(test)]
mod radio_tests {
    use super::*;

    #[test]
    fn parses_radio_rows() {
        let bullet = "\u{2022}";
        let row_ok = serde_json::json!({
            "videoId": "abc12345678",
            "title": {"runs": [{"text": "Next Song"}]},
            "longBylineText": {"runs": [
                {"text": "Test Artist"},
                {"text": format!(" {bullet} ")},
                {"text": "Some Album"},
                {"text": format!(" {bullet} ")},
                {"text": "3:21"}
            ]},
            "lengthText": {"runs": [{"text": "3:21"}]},
            "thumbnail": {"thumbnails": [
                {"url": "https://i.ytimg.com/vi/abc12345678/default.jpg"},
                {"url": "https://i.ytimg.com/vi/abc12345678/maxresdefault.jpg"}
            ]}
        });
        let row_dup = serde_json::json!({
            "videoId": "abc12345678",
            "title": {"runs": [{"text": "Duplicate"}]},
            "longBylineText": {"runs": [{"text": "X"}]}
        });
        let row_bad = serde_json::json!({
            "videoId": "NA",
            "title": {"runs": [{"text": "Bad"}]},
            "longBylineText": {"runs": [{"text": "Y"}]}
        });
        let value = serde_json::json!({
            "contents": {"wrapper": {"deeper": [
                {"playlistPanelVideoRenderer": row_ok},
                {"playlistPanelVideoRenderer": row_dup},
                {"playlistPanelVideoRenderer": row_bad}
            ]}}
        });
        let tracks = parse_innertube_next(&value);
        assert_eq!(tracks.len(), 1, "dup + invalid ids dropped");
        assert_eq!(tracks[0].id, "abc12345678");
        assert_eq!(tracks[0].title, "Next Song");
        assert_eq!(tracks[0].channel, "Test Artist");
        assert_eq!(tracks[0].duration_secs, 201);
        assert_eq!(
            tracks[0].thumbnail_url.as_deref(),
            Some("https://i.ytimg.com/vi/abc12345678/maxresdefault.jpg")
        );
    }
}
