//! YouTube search & streaming via an external `yt-dlp.exe` binary, driven
//! with plain `std::process::Command` (no extra crates). yt-dlp itself is
//! not bundled: the app looks for it next to the executable, in the working
//! directory, or on `PATH`, and online features degrade gracefully when it
//! is missing.

use std::path::{Path, PathBuf};
use std::process::Command;

/// One search hit from `ytsearch8:` — enough metadata to display, stream,
/// and query LRCLIB for synced lyrics.
#[derive(Clone, Debug)]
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
pub fn fetch_stream_audio(
    cmd: &CommandTemplate,
    video_id: &str,
    cached_url: Option<String>,
) -> Result<(Vec<u8>, Option<String>), String> {
    // yt-dlp signs URLs for a desktop web client; a browser UA matches.
    const DESKTOP_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64)";
    // Attempt 1: a cached URL that worked before (replay path).
    if let Some(url) = &cached_url {
        match download_url_to_cache_ua(video_id, url, DESKTOP_UA) {
            Ok(bytes) => return Ok((bytes, Some(url.clone()))),
            Err(err) => {
                // URL expired/403: invalidate by falling through to a
                // fresh yt-dlp resolution.
                eprintln!("stream: cached URL failed ({err}); re-resolving via yt-dlp");
            }
        }
    }
    // Attempt 2: yt-dlp resolves a fresh signed URL, then ranged HTTP.
    let url = resolve_stream_url(cmd, video_id)?;
    let bytes = download_url_to_cache_ua(video_id, &url, DESKTOP_UA)?;
    Ok((bytes, Some(url)))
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
/// stream extraction. Applied to every stream/download call.
/// Primary yt-dlp player-client args: cookie-free clients that don't
/// trigger the web "Sign in to confirm you're not a bot" gate.
const CLIENT_ARGS_PRIMARY: &str = "youtube:player_client=android_vr,web";
/// Second fallback: the plain android client — verified to bypass the bot
/// gate when the newer client sets are gated.
const CLIENT_ARGS_ANDROID: &str = "youtube:player_client=android";
/// Broadest format chain: prefer m4a audio, then any best-audio, then any
/// best stream — yt-dlp always resolves something available instead of
/// failing with "Requested format is not available".
const FORMAT_BESTAUDIO_M4A: &str = "bestaudio[ext=m4a]/bestaudio/best";
/// Fallback format: pure bestaudio/best (some clients expose no formats
/// the strict chain can match).
const FORMAT_BESTAUDIO: &str = "bestaudio/best";

/// Locate the bundled QuickJS-NG runtime (`qjs.exe`): next to the running
/// executable first, then the current working directory. yt-dlp uses it
/// via `--js-runtimes` to solve YouTube's JavaScript challenges without a
/// browser. None = not bundled (yt-dlp falls back to its JS handling).
pub fn find_qjs_runtime() -> Option<std::path::PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("qjs.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let cwd_candidate = std::path::PathBuf::from("qjs.exe");
    if cwd_candidate.is_file() {
        return Some(cwd_candidate);
    }
    None
}

/// Common yt-dlp argument prefix applied to EVERY invocation: force IPv4
/// (`-4`), and the bundled QuickJS runtime when available.
fn common_ytdlp_args() -> Vec<String> {
    let mut args = vec!["-4".to_owned()];
    if let Some(qjs) = find_qjs_runtime() {
        args.push("--js-runtimes".to_owned());
        args.push(format!("quickjs:{}", qjs.display()));
    }
    args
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


pub fn resolve_stream_url(cmd: &CommandTemplate, video_id: &str) -> Result<String, String> {
    let url = format!("https://www.youtube.com/watch?v={video_id}");

    // Attempt list (zero browser locking):
    // 1. NO --extractor-args: let yt-dlp's updated defaults pick their own
    //    working client; broad format chain so a format is always available.
    // 2. android_vr,web extractor-args with bestaudio/best (bot check or
    //    format error fallback).
    // 3. cookies.txt from disk, if present.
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
            "--no-warnings".to_owned(),
            "--quiet".to_owned(),
            "-g".to_owned(),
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
        let output = command
            .output()
            .map_err(|e| format!("cannot run yt-dlp: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first_line = stderr.lines().next().unwrap_or("unknown yt-dlp error");
            last_err = clean_stream_error(first_line);
            // Bot gate or transient failure: automatically try the next
            // attempt (alternate client / cookies file) instead of
            // surfacing the error to the UI.
            continue;
        }
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if stdout.is_empty() {
            last_err = "yt-dlp returned no stream URL".to_owned();
            continue;
        }
        // `-g` may print multiple URLs (video+audio); the audio stream is
        // the last line for `bestaudio` fallback chains.
        return Ok(stdout.lines().last().unwrap_or("").to_owned());
    }
    Err(last_err)
}

/// HTTP agent for direct googlevideo downloads: NativeTls, no global
/// timeout (a full song can take minutes on slow links; range requests
/// keep individual reads bounded instead).
fn stream_agent(user_agent: &str) -> ureq::Agent {
    ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .user_agent(user_agent)
        .build()
        .into()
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

/// Download a video's audio into the on-disk stream cache via ranged HTTP
/// requests and return the complete byte buffer for rodio decoding.
/// Blocking read — background thread only.
/// `download_url_to_cache` with an explicit User-Agent: InnerTube stream
/// URLs 403 unless fetched with the User-Agent of the client that produced
/// them. Cached files short-circuit before the UA matters.
pub fn download_url_to_cache_ua(
    video_id: &str,
    url: &str,
    user_agent: &str,
) -> Result<Vec<u8>, String> {
    let path = cached_audio_path(video_id, url);
    // Reuse a fully cached file (kept across restarts in %TEMP%).
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 0 {
            return std::fs::read(&path).map_err(|e| format!("cache read failed: {e}"));
        }
    }
    let bytes = parallel_range_download(url, user_agent)?;
    std::fs::write(&path, &bytes).map_err(|e| format!("cache write failed: {e}"))?;
    Ok(bytes)
}

/// Parallel ranged HTTP download: probe the total size, split it into
/// `CONNECTIONS` chunks, fetch them concurrently, stitch the pieces in
/// order. googlevideo throttles each connection to roughly realtime, so
/// 4 concurrent ranges finish a song in ~0.5s where one stream takes 40s+.
/// Any failing chunk fails the whole download (no partial cache pollution).
fn parallel_range_download(url: &str, user_agent: &str) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    const CONNECTIONS: u64 = 4;
    let agent = stream_agent(user_agent);
    // Probe: total size from `content-range: bytes 0-0/NNN`.
    let probe = agent
        .get(url)
        .header("Range", "bytes=0-0")
        .call()
        .map_err(|e| {
            // Surface HTTP status codes (ureq wraps them in its error type)
            // so callers can detect 403-expired URLs and re-resolve.
            match e {
                ureq::Error::StatusCode(code) => {
                    format!("stream probe failed: HTTP {code}")
                }
                _ => format!("stream probe failed: {e}"),
            }
        })?;
    let total: u64 = probe
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit('/').next())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .ok_or("stream probe: no content-range")?;
    if total == 0 {
        return Err("stream was empty".to_owned());
    }
    let chunk = total.div_ceil(CONNECTIONS);
    let mut handles = Vec::new();
    for i in 0..CONNECTIONS {
        let start = i * chunk;
        let end = ((i + 1) * chunk).saturating_sub(1).min(total - 1);
        if start > end {
            break;
        }
        let agent = agent.clone();
        let url = url.to_owned();
        handles.push(std::thread::spawn(move || -> Result<Vec<u8>, String> {
            let mut body = Vec::with_capacity((end - start + 1) as usize);
            agent
                .get(&url)
                .header("Range", &format!("bytes={start}-{end}"))
                .call()
                .map_err(|e| format!("range fetch failed: {e}"))?
                .body_mut()
                .as_reader()
                .read_to_end(&mut body)
                .map_err(|e| format!("range read failed: {e}"))?;
            Ok(body)
        }));
    }
    let mut bytes = Vec::with_capacity(total as usize);
    for handle in handles {
        bytes.extend_from_slice(&handle.join().map_err(|_| "range worker panicked")??);
    }
    Ok(bytes)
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
