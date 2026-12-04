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
    // 3. Plain artist string.
    if let Some(artist) = value.get("artist").and_then(|v| v.as_str()) {
        if !artist.trim().is_empty() {
            return Some(artist.to_owned());
        }
    }
    // 4. Channel/uploader, stripping the auto-generated " - Topic" suffix.
    // `strip_suffix` removes exactly one occurrence from the end — never
    // characters from the middle of the name.
    for key in ["uploader", "channel"] {
        if let Some(name) = value.get(key).and_then(|v| v.as_str()) {
            if !name.trim().is_empty() {
                let trimmed = name.strip_suffix(" - Topic").unwrap_or(name);
                return Some(trimmed.to_owned());
            }
        }
    }
    None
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
        if id.is_empty() {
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
        let channel = extract_artist(&value).unwrap_or_else(|| "Unknown artist".to_owned());
        let duration_secs = extract_duration(&value);
        tracks.push(OnlineTrack {
            id,
            title,
            channel,
            raw_channel,
            duration_secs,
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

/// True when the user's own query explicitly asks for videos/lyrics, in
/// which case the filter above must not apply.
fn query_wants_videos(query: &str) -> bool {
    let q = query.to_lowercase();
    q.contains("video") || q.contains("lyrics") || q.contains("lyric")
}

/// True when a result title carries one of the video/lyrics markers.
fn is_video_result(title: &str) -> bool {
    let lower = title.to_lowercase();
    VIDEO_TITLE_MARKERS.iter().any(|m| lower.contains(m))
}

/// Post-process raw flat-playlist lines into displayable tracks: strip
/// " - Topic" from channel names, drop official video / lyric video results
/// (unless the query asked for them), prioritize official audio channels,
/// and cap the list. Returns an empty vec when nothing survived.
fn finish_search(text: &str, query: &str) -> Vec<OnlineTrack> {
    let mut tracks = parse_search_lines(text);
    // Songs only: drop official video / lyric video results unless the
    // user explicitly typed "video" or "lyrics".
    if !query_wants_videos(query) {
        tracks.retain(|t| !is_video_result(&t.title));
    }
    // Prefer " - Topic" (official audio) channels first, keeping relative
    // order inside each group — a stable sort by "is official".
    tracks.sort_by_key(|t| {
        let official = t.raw_channel.to_lowercase().ends_with(" - topic");
        !official as u8
    });
    tracks.truncate(10);
    tracks
}

/// Run one yt-dlp flat-playlist search command and collect stdout. Returns
/// `None` when yt-dlp itself fails (its stderr's first line is the reason).
fn run_flat_search(cmd: &CommandTemplate, args: &[&str]) -> Result<String, String> {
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
        return Err(first_line.to_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Search YouTube Music's *Songs* filter:
/// `https://music.youtube.com/search?q=<query>#songs`. Without
/// `--flat-playlist` yt-dlp resolves each entry's full metadata, which is
/// what carries the artist `channel` and numeric `duration` (flat mode
/// returns `NA` for both). `--print` emits tab-separated fields per line,
/// so each line is reassembled into a JSON object before parsing. If the
/// Songs filter yields nothing, fall back to `ytsearch8:<query> official
/// audio`. Blocks — run on a background thread only.
pub fn search(cmd: &CommandTemplate, query: &str, _limit: u32) -> Result<Vec<OnlineTrack>, String> {
    // 1. YouTube Music Songs filter via its search URL.
    let encoded: String = urlencoding_lite(query);
    let songs_url = format!("https://music.youtube.com/search?q={encoded}#songs");
    let print_fmt = "%(id)s\t%(title)s\t%(channel)s\t%(duration)s";
    if let Ok(stdout) = run_flat_search(
        cmd,
        &[
            "--playlist-end",
            "8",
            "--no-warnings",
            "--quiet",
            "--ignore-errors",
            "--print",
            print_fmt,
            &songs_url,
        ],
    ) {
        let tracks = finish_search(&convert_print_lines(&stdout), query);
        if !tracks.is_empty() {
            return Ok(tracks);
        }
    }
    if let Ok(stdout) = run_flat_search(
        cmd,
        &[
            "--flat-playlist",
            "--dump-json",
            "--no-warnings",
            "--quiet",
            "--ignore-errors",
            &format!("ytsearch8:{query} official audio"),
        ],
    ) {
        let tracks = finish_search(&stdout, query);
        if !tracks.is_empty() {
            return Ok(tracks);
        }
    }
    Err("No online results found".to_owned())
}

/// Percent-encode a query for use in a URL path/query component. Bytes that
/// are unreserved (alphanumeric or `-._~`) pass through; everything else —
/// including CJK — becomes `%XX` (UTF-8).
fn urlencoding_lite(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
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
        if id.is_empty() {
            continue;
        }
        let title = parts.next().unwrap_or("").trim();
        let channel = parts.next().unwrap_or("").trim();
        let duration = parts.next().unwrap_or("").trim();
        let object = serde_json::json!({
            "id": id,
            "title": title,
            "channel": channel,
            "duration_string": duration,
        });
        out.push_str(&object.to_string());
        out.push('\n');
    }
    out
}

/// Outcome of a download-to-library attempt.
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
    // (case-insensitive — e.g. "Anne Marie - 2002" with artist
    // "Anne Marie"), don't prepend it a second time.
    let artist_known = !artist.trim().is_empty() && artist != "Unknown artist";
    let title_starts_with_artist = artist_known
        && title.to_lowercase().starts_with(&artist.to_lowercase());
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
    let output = cmd
        .command()
        .arg("-f")
        .arg("bestaudio[ext=m4a]/bestaudio")
        .arg("--no-warnings")
        .arg("--no-playlist")
        .arg("--windows-filenames")
        .arg("-o")
        .arg(output_template)
        .arg(&url)
        .output();
    let output = match output {
        Ok(o) => o,
        Err(e) => return DownloadOutcome::Failed(format!("cannot run yt-dlp: {e}")),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let first_line = stderr.lines().next().unwrap_or("unknown yt-dlp error");
        return DownloadOutcome::Failed(first_line.to_owned());
    }
    DownloadOutcome::Saved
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

/// Stream a video's audio directly through yt-dlp's stdout:
/// `-f "bestaudio[ext=m4a]/bestaudio" -o -`. yt-dlp handles YouTube's Range
/// chunking and throttling natively, so there's no 6-second agent timeout to
/// hit — we just collect the piped bytes until the child exits.
pub fn stream_audio_bytes(cmd: &CommandTemplate, video_id: &str) -> Result<Vec<u8>, String> {
    let url = format!("https://www.youtube.com/watch?v={video_id}");
    let mut child = cmd
        .command()
        .arg("-f")
        .arg("bestaudio[ext=m4a]/bestaudio")
        .arg("-o")
        .arg("-")
        .arg("--no-warnings")
        .arg(&url)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run yt-dlp: {e}"))?;
    let mut bytes = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        std::io::Read::read_to_end(&mut stdout, &mut bytes)
            .map_err(|e| format!("stream read failed: {e}"))?;
    }
    let status = child
        .wait()
        .map_err(|e| format!("yt-dlp exited abnormally: {e}"))?;
    if !status.success() {
        return Err("yt-dlp failed to download the audio stream".to_owned());
    }
    if bytes.is_empty() {
        return Err("stream was empty".to_owned());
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
        let text = r#"{"id":"abc123","title":"Test Song","artists":[{"name":"Real Artist"}],"uploader":"Some Channel - Topic","channel":"Better Name","duration":213.0}
{"id":"def456","title":"Other Song","uploader":"Chan 2","duration":null,"duration_string":"3:17"}
not json
{"id":"ghi789","title":"Third","channel":"C3","duration":95.4}"#;
        let tracks = parse_search_lines(text);
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].id, "abc123");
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
        let text = r#"{"id":"x1","title":"T1","channel":"One Direction - Topic","duration":180}
{"id":"x2","title":"T2","creators":[{"name":"Creator A"},"Creator B"],"duration_string":"1:02:05"}"#;
        let tracks = parse_search_lines(text);
        assert_eq!(tracks[0].channel, "One Direction");
        assert_eq!(tracks[1].channel, "Creator A, Creator B");
        assert_eq!(tracks[1].duration_secs, 3725);
    }

    #[test]
    fn converts_print_lines_to_json() {
        let text = "abc123\tHello\tAdele\t296\n\ndef456\t忘情水\t劉德華\tNA\n";
        let tracks = parse_search_lines(&convert_print_lines(text));
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].id, "abc123");
        assert_eq!(tracks[0].channel, "Adele");
        assert_eq!(tracks[0].duration_secs, 296);
        // Missing duration ("NA") falls back to 0 without breaking the row.
        assert_eq!(tracks[1].title, "忘情水");
        assert_eq!(tracks[1].duration_secs, 0);
    }

    #[test]
    fn strips_topic_suffix_once_preserving_cjk() {
        let text = r#"{"id":"c1","title":"不變的愛","channel":"Edwin Siu - Topic","duration":274}
{"id":"c2","title":"歌","channel":"泥土音樂Clay Music","duration":277}
{"id":"c3","title":"T","channel":"DJ - Topic - Topic","duration":10}"#;
        let tracks = parse_search_lines(text);
        // Single suffix strip — no over-trimming.
        assert_eq!(tracks[0].channel, "Edwin Siu");
        // CJK channel names without the suffix pass through untouched.
        assert_eq!(tracks[1].channel, "泥土音樂Clay Music");
        // Only one occurrence is removed (strip_suffix, not trim_end_matches).
        assert_eq!(tracks[2].channel, "DJ - Topic");
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_online_duration(0), "0:00");
        assert_eq!(format_online_duration(213), "3:33");
        assert_eq!(format_online_duration(3725), "1:02:05");
    }
}
