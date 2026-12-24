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
///
/// GLOBAL CONCURRENCY GATE: `command()` blocks the calling thread until a
/// slot is free — at most ONE background yt-dlp runs at a time (hard cap 2
/// when a foreground stream resolve competes with one background job).
/// This is the single choke point for every spawn site in the codebase
/// (`stream resolve, playlist search, metadata heal, download, warm-up,
/// lyrics .vtt subtitles` all build their Command here), so a storm of
/// concurrent callers (e.g. mass metadata heals) can never multiply
/// processes again. Slots are released via `YtdlpSlot` on drop (tree-kill
/// on timeout/exit is handled by each site's own kill logic; a leaked
/// slot self-heals because every holder is bounded by its own timeout).
#[derive(Clone, Debug)]
pub enum CommandTemplate {
    /// Explicit path to `yt-dlp.exe`.
    Path(PathBuf),
}

/// Maximum concurrently RUNNING yt-dlp processes: 1 background slot + 1
/// foreground slot. Callers that cannot make progress without their own
/// process (a foreground stream resolve) take the second slot; everything
/// else queues on the single background slot.
const YTDLP_MAX_CONCURRENT: usize = 2;

/// Maximum concurrently RUNNING DOWNLOAD yt-dlp processes. Downloads use
/// their own slot class so a playlist/album batch's workers (and queued
/// single saves) actually run in parallel instead of serializing behind the
/// single background slot shared with heals/searches/prewarms. Bounded at 2
/// — three concurrent extractors from one IP made YouTube stall/throttle
/// connections (the "stuck at 3/16" hang); each download also fetches
/// fragments with -N 4 internally.
const YTDLP_MAX_DOWNLOADS: usize = 3;

/// Live-slot counter for the download slot class.
static YTDLP_DOWNLOAD_SLOTS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);


/// Live-slot counter guarding every yt-dlp spawn.
static YTDLP_SLOTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// RAII token for one running yt-dlp process. Dropping it releases the
/// slot for the next queued caller. A FOREGROUND slot additionally lowers
/// the global `FOREGROUND_RESOLVE_ACTIVE` counter while a DOWNLOAD slot
/// decrements `YTDLP_DOWNLOAD_SLOTS` — each slot class releases exactly
/// the counter it incremented (a download slot decrementing the wrong
/// counter pinned the download pool at 2/2 forever, freezing album
/// batches right after the first two tracks).
#[derive(Clone, Copy)]
enum SlotKind {
    Background,
    Foreground,
    Download,
}

pub struct YtdlpSlot {
    kind: SlotKind,
}

impl Drop for YtdlpSlot {
    fn drop(&mut self) {
        match self.kind {
            SlotKind::Foreground => {
                set_foreground_resolve(false);
                YTDLP_SLOTS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
            SlotKind::Background => {
                YTDLP_SLOTS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
            SlotKind::Download => {
                YTDLP_DOWNLOAD_SLOTS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }
}

/// Acquire a yt-dlp slot, blocking up to `timeout` for one to free up.
/// `foreground` callers may use the second slot even while a background
/// job holds the first (so a user click never queues behind a heal);
/// background callers (heals, searches, downloads, subtitles) always
/// serialize behind whatever is running.
fn acquire_ytdlp_slot(foreground: bool, timeout: std::time::Duration) -> Option<YtdlpSlot> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let current = YTDLP_SLOTS.load(std::sync::atomic::Ordering::SeqCst);
        // Background callers never take the last slot: one slot stays
        // reserved for foreground stream resolves so a user action is not
        // starved by background work.
        let effective_cap = if foreground {
            YTDLP_MAX_CONCURRENT
        } else {
            YTDLP_MAX_CONCURRENT - 1
        };
        if current < effective_cap
            && YTDLP_SLOTS
                .compare_exchange(
                    current,
                    current + 1,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                )
                .is_ok()
        {
            // Raise the foreground counter on acquisition (not just on
            // drop) so download workers already mid-attempt-loop see it
            // instantly.
            let kind = if foreground {
                set_foreground_resolve(true);
                SlotKind::Foreground
            } else {
                SlotKind::Background
            };
            return Some(YtdlpSlot { kind });
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Acquire a DOWNLOAD slot (separate class, cap `YTDLP_MAX_DOWNLOADS`).
/// Download workers use this instead of the background slot so bulk
/// downloads actually run `YTDLP_MAX_DOWNLOADS` yt-dlp processes in
/// parallel; non-download work (heals, searches, prewarms) keeps its own
/// background cap and is never blocked by a long download.
fn acquire_ytdlp_download_slot(timeout: std::time::Duration) -> Option<YtdlpSlot> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let current = YTDLP_DOWNLOAD_SLOTS.load(std::sync::atomic::Ordering::SeqCst);
        if current < YTDLP_MAX_DOWNLOADS
            && YTDLP_DOWNLOAD_SLOTS
                .compare_exchange(
                    current,
                    current + 1,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                )
                .is_ok()
        {
            return Some(YtdlpSlot {
                kind: SlotKind::Download,
            });
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

impl CommandTemplate {
    /// Build a download-gated Command: blocks until a download slot is
    /// available (max `YTDLP_MAX_DOWNLOADS` concurrent download yt-dlp
    /// processes; heals/searches/prewarms use the separate `command()`
    /// background slot and are unaffected).
    pub fn command_download(&self) -> GatedCommand {
        GatedCommand {
            inner: self.command_ungated(),
            _slot: acquire_ytdlp_download_slot(std::time::Duration::from_secs(600)),
        }
    }
    /// Build a gated Command: BLOCKS until a background slot is available
    /// (max 1 concurrent background yt-dlp; the second slot is reserved
    /// for foreground stream resolves via `command_foreground`). The slot
    /// lives inside the returned `GatedCommand` — callers MUST keep the
    /// binding alive until the child is reaped (for `output()` this is
    /// automatic; for `spawn()` keep the `GatedCommand` binding in scope).
    pub fn command(&self) -> GatedCommand {
        GatedCommand {
            inner: self.command_ungated(),
            _slot: acquire_ytdlp_slot(false, std::time::Duration::from_secs(30)),
        }
    }

    /// Foreground-priority variant (stream resolve path): may take the
    /// second slot while a background job holds the first, so a user's
    /// click never queues behind background work.
    pub fn command_foreground(&self) -> GatedCommand {
        GatedCommand {
            inner: self.command_ungated(),
            _slot: acquire_ytdlp_slot(true, std::time::Duration::from_secs(30)),
        }
    }

    /// Ungated builder (both gated variants call this once a slot is held).
    fn command_ungated(&self) -> Command {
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

/// A `Command` bound to one global yt-dlp concurrency slot. The slot is
/// released when this value drops, so a spawned child's slot is held for
/// exactly as long as the caller keeps the binding alive (for `output()`,
/// the whole process run; for `spawn()`, until the caller reaps/kills the
/// child — every spawn site already polls to completion in-scope).
pub struct GatedCommand {
    inner: Command,
    _slot: Option<YtdlpSlot>,
}

impl GatedCommand {
    pub fn arg(&mut self, value: impl AsRef<std::ffi::OsStr>) -> &mut Self {
        self.inner.arg(value);
        self
    }

    pub fn stdout(&mut self, stdio: std::process::Stdio) -> &mut Self {
        self.inner.stdout(stdio);
        self
    }

    pub fn stderr(&mut self, stdio: std::process::Stdio) -> &mut Self {
        self.inner.stderr(stdio);
        self
    }

    /// Run to completion; the slot is held for the entire process run.
    /// The child's PID is registered in a global live-PID registry for the
    /// duration so Sonora's exit path can tree-kill stragglers.
    pub fn output(&mut self) -> std::io::Result<std::process::Output> {
        // Spawn manually (instead of Command::output) so we can capture the
        // PID for the exit-kill registry; behavior is otherwise identical.
        self.inner.stdout(std::process::Stdio::piped());
        self.inner.stderr(std::process::Stdio::piped());
        self.inner.stdin(std::process::Stdio::null());
        let child = self.inner.spawn()?;
        let pid = child.id();
        register_live_pid(pid);
        let result = child.wait_with_output();
        unregister_live_pid(pid);
        result
    }

    /// Like `output()`, but enforces a hard kill deadline: if the child is
    /// still running past `timeout`, its whole process tree is taskkilled
    /// and a failed output is synthesized. stdout is drained (null buffer —
    /// download attempts don't parse stdout); stderr is pumped on a helper
    /// thread so neither pipe can deadlock the deadline watcher.
    pub fn output_timeout(&mut self, timeout: std::time::Duration) -> std::io::Result<std::process::Output> {
        self.inner.stdout(std::process::Stdio::null());
        self.inner.stderr(std::process::Stdio::piped());
        self.inner.stdin(std::process::Stdio::null());
        let child = match self.inner.spawn() {
            Ok(c) => c,
            Err(e) => return Err(e),
        };
        let pid = child.id();
        register_live_pid(pid);
        let result = wait_with_timeout(child, timeout);
        unregister_live_pid(pid);
        result
    }

    /// Spawn the child; the slot stays held by THIS value until it drops,
    /// so the caller must keep the binding alive while the child runs.
    pub fn spawn(&mut self) -> std::io::Result<std::process::Child> {
        let child = self.inner.spawn()?;
        register_live_pid(child.id());
        Ok(child)
    }
}

// --- Live-PID registry for clean exit cleanup ------------------------------
// Every yt-dlp child spawned through GatedCommand registers its PID here;
// Sonora's exit path calls kill_all_live_pids() so no yt-dlp.exe survives
// the app closing (playback/kill logic elsewhere already reaps children in
// the normal flow; this only guards abrupt shutdown / downloads in flight).

static LIVE_PIDS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<u32>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

fn register_live_pid(pid: u32) {
    if let Ok(mut set) = LIVE_PIDS.lock() {
        set.insert(pid);
    }
}

fn unregister_live_pid(pid: u32) {
    if let Ok(mut set) = LIVE_PIDS.lock() {
        set.remove(&pid);
    }
}

/// Tree-kill every registered live yt-dlp PID. Called from the app's exit
/// path AND from the playlist-batch Cancel button, so canceling a batch
/// kills the currently running download children immediately instead of
/// only stopping unstarted jobs. Safe to call multiple times.
pub fn kill_all_live_pids() {
    let Ok(mut set) = LIVE_PIDS.lock() else {
        return;
    };
    for pid in set.iter() {
        taskkill_tree(*pid);
    }
    set.clear();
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
/// `run_flat_search` with a hard wall-clock timeout: the child yt-dlp
/// process is killed after `secs` seconds so a hung network fetch can
/// never leave the Albums tab stuck on "Loading releases..." forever.
fn run_flat_search_timeout(
    cmd: &CommandTemplate,
    args: &[&str],
    secs: u64,
) -> Result<String, String> {
    use std::io::Read;
    let mut command = cmd.command();
    // Belt-and-braces: yt-dlp's own network timeout caps per-request
    // stalls, our kill switch caps the whole run.
    command.arg("--socket-timeout").arg("10");
    for arg in args {
        command.arg(arg);
    }
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW is applied by CommandTemplate::command already.
    }
    let mut child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run yt-dlp: {e}"))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    // Poll stdout to EOF (pipe would otherwise block on a full buffer).
    let mut stdout_bytes: Vec<u8> = Vec::new();
    let mut stdout_pipe = child.stdout.take().expect("stdout piped");
    let _ = std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let _ = stdout_pipe.read_to_end(&mut stdout_bytes);
        });
        loop {
            if child.try_wait().is_ok_and(|st| st.is_some()) {
                let _ = reader.join();
                break;
            }
            if std::time::Instant::now() > deadline {
                let _ = child.kill();
                let _ = reader.join();
                return Err(format!("yt-dlp timed out after {secs}s"));
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        Ok(())
    });
    let status = child.try_wait().ok().flatten();
    let ok = status.map(|st| st.success()).unwrap_or(false);
    if !ok {
        // Killed on timeout already returned; non-zero exit without
        // stderr plumbing: report generic failure (stderr read is best
        // effort).
        return Err("yt-dlp exited with an error".to_owned());
    }
    Ok(String::from_utf8_lossy(&stdout_bytes).to_string())
}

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
    // One shared keep-alive agent for ALL InnerTube calls: /search and
    // /browse reuse the same pooled TLS connection instead of paying a
    // fresh handshake per request.
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    let agent = AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .provider(ureq::tls::TlsProvider::NativeTls)
                    .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                    .build(),
            )
            .max_idle_connections(8)
            .timeout_global(Some(std::time::Duration::from_secs(8)))
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64)")
            .build()
            .into()
    });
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

/// Fast InnerTube videos-only search (used by the "MV" search filter tab).
pub fn innertube_video_search(query: &str) -> Result<SongSearchPage, String> {
    const ENDPOINT: &str = "https://music.youtube.com/youtubei/v1/search?prettyPrint=false";
    const PARAMS_VIDEOS_ENCODED: &str = "EgWKAQIQAWoKEAkQBRAKEAMQBA%3D%3D";

    let mut last_err = String::from("MV search returned 0 tracks");
    for params in [Some(PARAMS_VIDEOS_ENCODED), None] {
        let mut body = serde_json::json!({
            "context": innertube_client_context(),
            "query": query,
        });
        if let Some(p) = params {
            body["params"] = serde_json::json!(p);
        }
        match innertube_post(ENDPOINT, body) {
            Ok(value) => {
                let (videos, cont) = parse_innertube_songs(&value);
                if !videos.is_empty() {
                    return Ok((videos, cont));
                }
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
    // Duration: album/song rows often put it in a FIXED column rather than
    // the flexible ones — check fixedColumns[0] first, then sweep EVERY run
    // of every flexColumn for an MM:SS / H:MM:SS token.
    let mut duration_secs = row
        .pointer("/fixedColumns/0/musicResponsiveListItemFixedColumnRenderer/text/runs/0/text")
        .and_then(|v| v.as_str())
        .and_then(parse_mmss)
        .unwrap_or(0);
    if duration_secs == 0 {
        duration_secs = row
            .pointer("/flexColumns")
            .and_then(|v| v.as_array())
            .map(|cols| {
                for col in cols {
                    if let Some(runs) = col
                        .pointer("/musicResponsiveListItemFlexColumnRenderer/text/runs")
                        .and_then(|v| v.as_array())
                    {
                        for r in runs.iter().rev() {
                            if let Some(text) = r.get("text").and_then(|t| t.as_str()) {
                                if let Some(secs) = parse_mmss(text) {
                                    return secs;
                                }
                            }
                        }
                    }
                }
                0
            })
            .unwrap_or(0);
    }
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
    /// Failed (the reason is logged to stderr at the failure site).
    Failed,
    /// Cancelled by the user from the single-track progress pill; no
    /// file was left behind.
    Cancelled,
}

/// Resolve a video's real artist/title via `--dump-json --no-download`
/// (one quick metadata query) — used before saving when the search result
/// lacked artist info so the file lands as "<Artist> - <Title>.<ext>".
/// Metadata resolved from one `yt-dlp --dump-json` call (or a
/// `--write-info-json` file). `track_number`, `disc_number` and `genre`
/// are usually None — YouTube only exposes them on some music videos —
/// and are stamped into tags only when present.
pub struct ResolvedMeta {
    pub artist: String,
    pub album: Option<String>,
    pub date: Option<String>,
    pub track_number: Option<String>,
    pub disc_number: Option<String>,
    pub genre: Option<String>,
}

/// Read a JSON field as a number-first, string-fallback tag value (the
/// same shape `release_year` taught us: yt-dlp emits integers as JSON
/// numbers, and `.as_str()` silently misses them).
fn json_num_or_str(value: &serde_json::Value, key: &str) -> Option<String> {
    match value.get(key) {
        Some(serde_json::Value::Number(n)) => n.as_i64().map(|v| v.to_string()),
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        _ => None,
    }
}

/// Parse one yt-dlp metadata JSON payload (dump-json output or a
/// `--write-info-json` file — same field shapes) into `ResolvedMeta`.
/// `release_year` is a JSON INTEGER (e.g. 2010), so read it number-first
/// — `.as_str()` silently misses it. No upload_date fallback:
/// non-album uploads shouldn't carry a misleading year. `track` is a
/// TITLE string, not a number, so `track_number` only accepts fully
/// numeric values.
pub fn parse_resolved_meta(value: &serde_json::Value) -> ResolvedMeta {
    let artist = extract_artist(value).unwrap_or_else(|| "Unknown Artist".to_owned());
    let mut album = value
        .get("album")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .filter(|a| !a.trim().is_empty());
    let mut date = json_num_or_str(value, "release_year").or_else(|| {
        value
            .get("release_date")
            .and_then(|v| v.as_str())
            .filter(|d| d.len() >= 4 && d[..4].chars().all(|c| c.is_ascii_digit()))
            .map(|d| d[..4].to_owned())
    });
    let track_number = json_num_or_str(value, "track_number")
        .filter(|t| t.chars().all(|c| c.is_ascii_digit()));
    let disc_number = json_num_or_str(value, "disc_number");
    let genre = value
        .get("genre")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|g| !g.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            value
                .get("genres")
                .and_then(|v| v.as_array())
                .and_then(|list| {
                    list.iter().filter_map(|g| g.as_str()).find(|g| {
                        let t = g.trim();
                        !t.is_empty()
                            && !matches!(
                                t.to_ascii_lowercase().as_str(),
                                "music" | "unknown" | "unknown genre"
                            )
                    })
                })
                .map(|g| g.trim().to_owned())
        });
    // Narrow Art Track fallback: auto-generated music videos carry the
    // album and ℗ year ONLY in their description text. Applied only when
    // yt-dlp returned nothing, and never from `upload_date`.
    let description = value
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let is_art_track = description.contains("Auto-generated by YouTube.")
        || description.starts_with("Provided to YouTube by ");
    if is_art_track {
        if date.is_none() {
            date = art_track_year(description);
        }
        if album.is_none() {
            album = art_track_album(description);
        }
    }
    ResolvedMeta {
        artist,
        album,
        date,
        track_number,
        disc_number,
        genre,
    }
}

/// Extract the release year from an Art Track description: prefer
/// "Released on: YYYY(-MM-DD)", else the ℗ line ("℗ 2025 Warner...").
/// Sanity-checked to 1900..=2100 so stray numbers never become a year.
fn art_track_year(description: &str) -> Option<String> {
    for line in description.lines() {
        let line = line.trim();
        if let Some(rest) = line
            .strip_prefix("Released on:")
            .map(str::trim)
            .filter(|d| d.len() >= 4 && d[..4].chars().all(|c| c.is_ascii_digit()))
        {
            return valid_year(&rest[..4]);
        }
        if let Some(rest) = line.strip_prefix('℗').map(str::trim) {
            if let Some(year) = rest.split_whitespace().next() {
                if year.len() == 4 && year.chars().all(|c| c.is_ascii_digit()) {
                    return valid_year(year);
                }
            }
        }
    }
    None
}

fn valid_year(text: &str) -> Option<String> {
    text.parse::<u32>()
        .ok()
        .filter(|y| (1900..=2100).contains(y))
        .map(|y| y.to_string())
}

/// Extract the album title from an Art Track description: the
/// "Title · Artist..." line (contains " · "), followed by the next
/// non-empty line. That next line is rejected when it's a legal/catalog
/// marker (℗, ©, "Released on:", the boilerplate openers) — in that
/// layout there is no separate album line and we keep the tag empty.
fn art_track_album(description: &str) -> Option<String> {
    const REJECT_PREFIXES: [&str; 5] = [
        "℗", "©", "Released on:", "Provided to YouTube", "Auto-generated",
    ];
    let lines: Vec<&str> = description.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        let line = line.trim();
        if !line.contains(" · ") || line.starts_with("Provided to YouTube") {
            continue;
        }
        for next in lines.iter().skip(i + 1) {
            let next = next.trim();
            if next.is_empty() {
                continue;
            }
            let lower = next.to_lowercase();
            if REJECT_PREFIXES
                .iter()
                .any(|p| lower.starts_with(&p.to_lowercase()))
            {
                return None;
            }
            return Some(next.to_owned());
        }
    }
    None
}

pub fn resolve_metadata(
    cmd: &CommandTemplate,
    video_id: &str,
) -> Result<ResolvedMeta, String> {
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
    Ok(parse_resolved_meta(&value))
}

/// Public variant for callers that resolve metadata themselves: records
/// the album/date actually being forwarded to the remux.
pub fn log_resolve_result(video_id: &str, album: &Option<String>, date: &Option<String>) {
    log_remux_diag(&format!(
        "resolve_metadata ok: id={video_id} album={:?} date={:?} (forwarded to remux)",
        album.as_deref().unwrap_or(""),
        date.as_deref().unwrap_or("")
    ));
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
    /// yt-dlp download into the target folder. `base_name` is the
    /// "<Title>" filename stem; `artist`/`title`/`album`/`date` are the
    /// text tags stamped during the faststart remux (artist/title fall
    /// back to splitting `base_name` when the caller has no real values).
    /// `track`/`disc`/`genre` are optional extras (album batches know the
    /// track position); `comment` overrides the default source-URL stamp.
    Online {
        video_id: String,
        base_name: String,
        artist: Option<String>,
        title: Option<String>,
        album: Option<String>,
        date: Option<String>,
        track: Option<String>,
        disc: Option<String>,
        genre: Option<String>,
        comment: Option<String>,
    },
}

/// Outcome of one playlist-download entry.
pub enum PlaylistDownloadOutcome {
    /// A worker just picked the job up and is downloading it now (label
    /// tracking only — does not count toward the batch's done counter).
    Picked,
    Done,
    Skipped,
    Failed(String),
}

/// Build the OS-safe `"Artist - Title"` base filename for a track: strips
/// invalid Windows characters (`\ / : * ? " < > |`), avoids duplicating the
/// artist when the title already starts with it, and falls back to the bare
/// title when the artist is unknown/empty.
/// Batch-download filename base: just the sanitized track title — all
/// download paths save "<Title>.m4a" consistently (artist lives in the
/// embedded tags now, not the filename).
pub fn playlist_track_base_name(_artist: &str, title: &str) -> String {
    sanitize_filename_part(title)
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
                PlaylistDownloadItem::Online {
                    video_id,
                    base_name,
                    artist,
                    title,
                    album,
                    date,
                    track,
                    disc,
                    genre,
                    comment,
                } => {
                    let template = folder.join(format!("{base_name}.%(ext)s"));
                    // %(ext)s resolves at runtime, so detect an
                    // already-downloaded file via the common audio outputs:
                    // a redundant job never re-spawns yt-dlp (this also
                    // guards against the same id being downloaded by a
                    // concurrent single-save flow).
                    let stem = folder.join(&base_name);
                    let already = ["m4a", "webm", "opus", "mp3"]
                        .iter()
                        .any(|ext| stem.with_extension(ext).exists());
                    if already {
                        let _ = tx.send((index, PlaylistDownloadOutcome::Skipped));
                        continue;
                    }
                    // Label tracking: the pill should show a track that is
                    // genuinely downloading RIGHT NOW, not merely queued.
                    let _ = tx.send((index, PlaylistDownloadOutcome::Picked));
                    // Real tags when the caller knows them; otherwise
                    // split "Artist - Title" out of base_name so the
                    // artist is never dropped. Album/year/genre aren't
                    // known in playlist context — the single download
                    // pass writes this track's info json (unique stem)
                    // and the remux merges whatever YouTube exposes.
                    let (tag_artist, tag_title) = match (&artist, &title) {
                        (Some(a), Some(t)) => (a.as_str(), t.as_str()),
                        _ => split_base_name_tags(&base_name),
                    };
                    let need_info = album.is_none() || date.is_none() || genre.is_none();
                    let info_json = need_info.then(|| {
                        // Unique per-track path next to the output:
                        // yt-dlp replaces %(ext)s with "info.json" for
                        // --write-info-json, and the job stem is already
                        // collision-free within the folder — concurrent
                        // workers never share one.
                        std::path::PathBuf::from(
                            template.display().to_string().replace("%(ext)s", "info.json"),
                        )
                    });
                    let extra = ExtraTags {
                        track: track.clone(),
                        disc: disc.clone(),
                        genre: genre.clone(),
                        comment: comment.clone(),
                    };
                    match download_audio_with_template(
                        &cmd,
                        video_id,
                        &template.display().to_string(),
                        tag_title,
                        tag_artist,
                        album.as_deref(),
                        date.as_deref(),
                        &extra,
                        None,
                        info_json.as_ref(),
                    ) {
                        DownloadOutcome::Saved => PlaylistDownloadOutcome::Done,
                        DownloadOutcome::Failed => PlaylistDownloadOutcome::Failed(String::from("yt-dlp download failed")),
                        // Batch cancel never routes through this token
                        // (None is passed), but the match must stay
                        // exhaustive; treat it like a failure.
                        DownloadOutcome::Cancelled => {
                            PlaylistDownloadOutcome::Failed(String::from("cancelled"))
                        }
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

/// Fail-fast network flags for DOWNLOAD commands only. Without these a
/// stalled connection blocks its worker forever (a playlist batch froze at
/// "3/16" because three workers each sat on a hung socket); a 20s socket
/// timeout plus tight retry caps turns a stall into a quick attempt
/// failure so the chain falls through to the next client.
const DOWNLOAD_NET_ARGS: &[&str] = &[
    "--socket-timeout",
    "20",
    "--retries",
    "2",
    "--fragment-retries",
    "2",
];

/// Per-attempt safety timeout applied in Rust on top of the yt-dlp flags:
/// a download attempt (incl. the faststart remux window) that exceeds this
/// gets its whole process tree killed so a worker can never freeze
/// permanently even if yt-dlp's own timeouts misfire.
const DOWNLOAD_ATTEMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Number of foreground stream resolves currently in flight (user clicking
/// Play). A COUNTER, not a bool: two overlapping resolves each inc/dec, so
/// the value can never get stuck non-zero through an unbalanced clear (the
/// stuck-flag spin was what froze tracks 3-10 of a batch after the first
/// two finished).
static FOREGROUND_RESOLVE_ACTIVE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Mark a foreground stream resolve as started/finished. Called on
/// foreground slot acquire/drop; MUST stay balanced (inc on acquire, dec
/// on Drop).
fn begin_foreground_resolve() {
    FOREGROUND_RESOLVE_ACTIVE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

pub fn set_foreground_resolve(active: bool) {
    if active {
        begin_foreground_resolve();
    } else {
        FOREGROUND_RESOLVE_ACTIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// True when a foreground stream resolve is active (for download workers).
fn foreground_resolve_active() -> bool {
    FOREGROUND_RESOLVE_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) > 0
}

/// True when the download pool is at capacity (all download slots held).
/// Audio prewarms check this to defer non-critical cache fills while
/// downloads saturate the connection.
pub fn download_slots_busy() -> bool {
    YTDLP_DOWNLOAD_SLOTS.load(std::sync::atomic::Ordering::SeqCst) >= YTDLP_MAX_DOWNLOADS
}

/// Tree-kill one PID via taskkill /T /F (yt-dlp spawns ffmpeg children for
/// the FixupM4a pass, so a tree kill is required). Missing PID = fine.
fn taskkill_tree(pid: u32) {
    let mut kill = std::process::Command::new("taskkill");
    kill.args(["/PID", &pid.to_string(), "/T", "/F"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        kill.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let _ = kill.output();
}

/// Run `child` to completion with a hard kill deadline. Pumps stderr on a
/// helper thread (waiting on the deadline while wait_with_output holds the
/// pipe could deadlock on a full pipe buffer), then returns the output.
/// On timeout the whole process tree is killed and a failed status is
/// synthesized so the caller falls through to its next attempt.
fn wait_with_timeout(
    mut child: std::process::Child,
    timeout: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    use std::sync::mpsc::RecvTimeoutError;
    let mut stderr_pipe = child.stderr.take();
    let (stderr_tx, stderr_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        let _ = stderr_tx.send(buf);
    });
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // The child exited, but a grandchild (qjs.exe) may still
                // hold the stderr pipe handle a few seconds longer. Bound
                // the wait: past 3s, proceed without stderr (download
                // attempts only need the exit code; stderr is best-effort
                // diagnostics) and let the pump thread finish on its own.
                let stderr_buf = match stderr_rx.recv_timeout(std::time::Duration::from_secs(3)) {
                    Ok(buf) => buf,
                    Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => Vec::new(),
                };
                return Ok(std::process::Output {
                    status,
                    stdout: Vec::new(),
                    stderr: stderr_buf,
                });
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    taskkill_tree(child.id());
                    let _ = child.wait();
                    return Ok(std::process::Output {
                        status: {
                            #[cfg(windows)]
                            {
                                use std::os::windows::process::ExitStatusExt;
                                std::process::ExitStatus::from_raw(1)
                            }
                            #[cfg(not(windows))]
                            {
                                std::process::ExitStatus::new(1)
                            }
                        },
                        stdout: Vec::new(),
                        stderr: b"download attempt timed out".to_vec(),
                    });
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return Err(e),
        }
    }
}

pub fn download_audio(
    cmd: &CommandTemplate,
    video_id: &str,
    folder: &std::path::Path,
    artist: &str,
    title: &str,
    album: Option<&str>,
    date: Option<&str>,
    extra: &ExtraTags,
    cancel: Option<&CancelToken>,
    info_json: Option<&std::path::PathBuf>,
) -> DownloadOutcome {
    warn_if_no_ffmpeg();
    // "<Title>" output name — artist is embedded as a tag, not prefixed
    // into the filename (all download paths save consistently).
    let base = sanitize_filename_part(title);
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
        // Parallel fragment fetch (-N 4): speeds up DASH/segmented sources;
        // single-fragment progressive m4a streams ignore it. No aria2c.
        args.extend(["-N".to_owned(), "4".to_owned()]);
        args.extend(DOWNLOAD_NET_ARGS.iter().map(|s| s.to_string()));
        args.extend([
            "-f".to_owned(),
            fmt.to_owned(),
            "--no-playlist".to_owned(),
            "--windows-filenames".to_owned(),
            // FixupM4a (NOT the generic "ffmpeg:" bucket): with --fixup
            // force it runs on every m4a download and remuxes the
            // fragmented DASH container into a standard MP4 with `moov`
            // at the front — without it Windows Media Player stalls at
            // 0:00 (VLC tolerates the broken layout, WMP does not).
            "--fixup".to_owned(),
            "force".to_owned(),
            "--postprocessor-args".to_owned(),
            "FixupM4a:-movflags +faststart".to_owned(),
            "-o".to_owned(),
            output_template.display().to_string(),
        ]);
        // Single-pass metadata (same as download_audio_with_template):
        // --write-info-json is a BOOLEAN flag; the per-track destination
        // comes from the second "-o infojson:<path>.%(ext)s" template.
        // Without this the single-track chain never writes an info json
        // and the remux can only apply caller tags.
        if let Some(p) = info_json {
            args.push("--write-info-json".to_owned());
            let info_template = p
                .to_string_lossy()
                .trim_end_matches(".info.json")
                .to_owned();
            args.push("-o".to_owned());
            args.push(format!("infojson:{info_template}.%(ext)s"));
        }
        // yt-dlp only remuxes when it can FIND ffmpeg; without this the
        // FixupM4a step is skipped silently and the file stays fragmented.
        // Pass the located binary explicitly (bundled next to Sonora.exe
        // is NOT on the system PATH). Omitted entirely when ffmpeg is
        // missing (an empty value makes yt-dlp fail).
        if let Some(p) = locate_ffmpeg() {
            args.push("--ffmpeg-location".to_owned());
            args.push(p.display().to_string());
        }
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
    attempts.push(build_attempt(FORMAT_AAC_M4A, None, None));
    attempts.push(build_attempt(FORMAT_BESTAUDIO, Some(CLIENT_ARGS_PRIMARY), None));
    attempts.push(build_attempt(FORMAT_AAC_M4A, Some(CLIENT_ARGS_ANDROID), None));
    if let Some(cookies_path) = find_cookies_file() {
        attempts.push(build_attempt(
            FORMAT_AAC_M4A,
            Some(CLIENT_ARGS_ANDROID),
            Some(&cookies_path),
        ));
    }

    for args in &attempts {
        if let Some(token) = cancel {
            if token.load(std::sync::atomic::Ordering::Relaxed) {
                return DownloadOutcome::Cancelled;
            }
        }
        // Playback priority: while a foreground stream resolve (user
        // clicking Play) is in flight, hold off STARTING a new download
        // attempt so the resolve gets the network headroom. HARD-CAPPED at
        // 10s: a leaked/stuck flag must never freeze the whole batch (this
        // unbounded loop is exactly what stopped tracks 3-10 from spawning
        // after the first two finished).
        let mut pause_waited = std::time::Duration::ZERO;
        while foreground_resolve_active() && pause_waited < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(200));
            pause_waited += std::time::Duration::from_millis(200);
        }
        let mut command = cmd.command_download();
        for arg in args {
            command.arg(arg);
        }
        let output = match command.output_timeout(DOWNLOAD_ATTEMPT_TIMEOUT) {
            Ok(o) => o,
            Err(_) => return DownloadOutcome::Failed,
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first_line = stderr.lines().next().unwrap_or("unknown yt-dlp error");
            eprintln!("yt-dlp download attempt failed: {first_line}");
            continue; // gated or failed: try the next attempt
        }
        remux_m4a_faststart(
            &output_template.display().to_string(),
            title,
            artist,
            album,
            date,
            &extra.with_comment(video_id),
            cancel,
            info_json,
        );
        return DownloadOutcome::Saved;
    }
    if let Some(p) = info_json {
        let _ = std::fs::remove_file(p);
    }
    DownloadOutcome::Failed
}

/// Cancellation token shared between the single-track progress pill and
/// the download thread. When set, the in-flight yt-dlp child is killed
/// (Cancel button calls kill_all_live_pids) and the download chain stops
/// between attempts, returning `Cancelled` instead of `Failed`.
pub type CancelToken = std::sync::Arc<std::sync::atomic::AtomicBool>;

/// Download one online track's audio to an EXACT user-chosen path (the
/// "Save Offline (.m4a)" save dialog). Same yt-dlp attempt chain as
/// `download_audio`, but the output template uses the full chosen file
/// path (extension stripped — yt-dlp appends the real container ext).
pub fn download_audio_to_path(
    cmd: &CommandTemplate,
    video_id: &str,
    path: &std::path::Path,
    artist: &str,
    title: &str,
    album: Option<&str>,
    date: Option<&str>,
    extra: &ExtraTags,
    cancel: Option<&CancelToken>,
    info_json: Option<&std::path::PathBuf>,
) -> DownloadOutcome {
    warn_if_no_ffmpeg();
    let stem = path
        .with_extension("")
        .display()
        .to_string();
    download_audio_with_template(
        cmd,
        video_id,
        &format!("{stem}.%(ext)s"),
        title,
        artist,
        album,
        date,
        extra,
        cancel,
        info_json,
    )
}

/// Run yt-dlp with an explicit output template through the standard
/// attempt chain (broad formats, android_vr/web, then cookies.txt).
fn download_audio_with_template(
    cmd: &CommandTemplate,
    video_id: &str,
    output_template: &str,
    title: &str,
    artist: &str,
    album: Option<&str>,
    date: Option<&str>,
    extra: &ExtraTags,
    cancel: Option<&CancelToken>,
    // When Some, `--write-info-json` is added to the SAME yt-dlp pass
    // (no separate `resolve_metadata` round-trip). The path is the unique
    // per-track `<stem>.info.json`; it is parsed and deleted by the remux
    // step. Concurrent downloads each get their own path, so canceling
    // one never wipes another's file.
    info_json: Option<&std::path::PathBuf>,
) -> DownloadOutcome {
    let url = format!("https://www.youtube.com/watch?v={video_id}");
    let mut attempts: Vec<Vec<String>> = Vec::new();
    let build_attempt = |fmt: &str,
                         extractor: Option<&str>,
                         cookies: Option<&std::path::PathBuf>|
     -> Vec<String> {
        let mut args = common_ytdlp_args();
        // Parallel fragment fetch (-N 4): speeds up DASH/segmented sources;
        // single-fragment progressive m4a streams ignore it. No aria2c.
        args.extend(["-N".to_owned(), "4".to_owned()]);
        args.extend(DOWNLOAD_NET_ARGS.iter().map(|s| s.to_string()));
        args.extend([
            "-f".to_owned(),
            fmt.to_owned(),
            "--no-playlist".to_owned(),
            "--windows-filenames".to_owned(),
            "--fixup".to_owned(),
            "force".to_owned(),
            // FixupM4a (NOT the generic "ffmpeg:" bucket): with --fixup
            // force it runs on every m4a download and remuxes the
            // fragmented DASH container into a standard MP4 with `moov`
            // at the front — without it Windows Media Player stalls at
            // 0:00 (VLC tolerates the broken layout, WMP does not).
            "--postprocessor-args".to_owned(),
            "FixupM4a:-movflags +faststart".to_owned(),
            "-o".to_owned(),
            output_template.to_owned(),
        ]);
        // Single-pass metadata: write this track's info JSON in the same
        // download pass (no separate --dump-json round-trip). NOTE:
        // --write-info-json is a BOOLEAN flag — the per-track destination
        // comes from a second "-o infojson:<path>.%(ext)s" template, and
        // the parsed file is that template with %(ext)s -> info.json.
        // Concurrent downloads each get their own path, so canceling one
        // never wipes another's file.
        if let Some(p) = info_json {
            args.push("--write-info-json".to_owned());
            let info_template = p
                .to_string_lossy()
                .trim_end_matches(".info.json")
                .to_owned();
            args.push("-o".to_owned());
            args.push(format!("infojson:{info_template}.%(ext)s"));
        }
        // yt-dlp only remuxes when it can FIND ffmpeg; without this the
        // FixupM4a step is skipped silently and the file stays fragmented.
        // Pass the located binary explicitly (bundled next to Sonora.exe
        // is NOT on the system PATH). Omitted entirely when ffmpeg is
        // missing (an empty value makes yt-dlp fail).
        if let Some(p) = locate_ffmpeg() {
            args.push("--ffmpeg-location".to_owned());
            args.push(p.display().to_string());
        }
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
    attempts.push(build_attempt(FORMAT_AAC_M4A, None, None));
    attempts.push(build_attempt(FORMAT_BESTAUDIO, Some(CLIENT_ARGS_PRIMARY), None));
    attempts.push(build_attempt(FORMAT_AAC_M4A, Some(CLIENT_ARGS_ANDROID), None));
    if let Some(cookies_path) = find_cookies_file() {
        attempts.push(build_attempt(
            FORMAT_AAC_M4A,
            Some(CLIENT_ARGS_ANDROID),
            Some(&cookies_path),
        ));
    }

    for args in &attempts {
        if let Some(token) = cancel {
            if token.load(std::sync::atomic::Ordering::Relaxed) {
                return DownloadOutcome::Cancelled;
            }
        }
        // Playback priority: hold off starting a new attempt while a
        // foreground stream resolve (user clicking Play) is in flight.
        // HARD-CAPPED at 10s (same leak guard as download_audio).
        let mut pause_waited = std::time::Duration::ZERO;
        while foreground_resolve_active() && pause_waited < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(200));
            pause_waited += std::time::Duration::from_millis(200);
        }
        let mut command = cmd.command_download();
        for arg in args {
            command.arg(arg);
        }
        let output = match command.output_timeout(DOWNLOAD_ATTEMPT_TIMEOUT) {
            Ok(o) => o,
            Err(_) => return DownloadOutcome::Failed,
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first_line = stderr.lines().next().unwrap_or("unknown yt-dlp error");
            eprintln!("yt-dlp download attempt failed: {first_line}");
            // Attempt failed: drop THIS track's info json so a cancel or
            // failure never leaves a stale file behind (only this exact
            // path — concurrent workers each own their own).
            if let Some(p) = info_json {
                let _ = std::fs::remove_file(p);
            }
            continue; // gated or failed: try the next attempt
        }
        // The remux step merges the info json's tags with the caller's
        // (caller values win) and always deletes the file.
        remux_m4a_faststart(
            output_template,
            title,
            artist,
            album,
            date,
            &extra.with_comment(video_id),
            cancel,
            info_json,
        );
        return DownloadOutcome::Saved;
    }
    // All attempts exhausted: make sure no info json survives a failed
    // download either.
    if let Some(p) = info_json {
        let _ = std::fs::remove_file(p);
    }
    DownloadOutcome::Failed
}

/// Split a "Artist - Title" base name into (artist, title) for tag
/// embedding. A bare title (no separator) yields an empty artist.
fn split_base_name_tags(base_name: &str) -> (&str, &str) {
    match base_name.find(" - ") {
        Some(p) if p > 0 => (&base_name[..p], &base_name[p + 3..]),
        _ => ("", base_name),
    }
}

/// Return true when a metadata string is non-empty and not a placeholder
/// like "Unknown Artist" or "Local Files".
fn is_usable_tag(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    !matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "unknown" | "unknown artist" | "unknown album" | "local files"
    )
}

/// Optional extra text tags threaded from the callers into the remux.
/// Every field is only written when non-empty; nothing here adds cover
/// art or re-encoding.
#[derive(Default, Clone)]
pub struct ExtraTags {
    pub track: Option<String>,
    pub disc: Option<String>,
    pub genre: Option<String>,
    /// Source URL (https://www.youtube.com/watch?v=<id>) — stamped as the
    /// comment tag whenever the video id is known.
    pub comment: Option<String>,
}

impl ExtraTags {
    /// Fill the comment with the source watch URL when the caller didn't
    /// already supply one.
    fn with_comment(&self, video_id: &str) -> ExtraTags {
        let usable =
            |v: &Option<String>| v.as_deref().map(str::trim).unwrap_or("").len() > 0;
        let mut out = self.clone();
        if !usable(&out.comment) {
            out.comment = Some(format!("https://www.youtube.com/watch?v={video_id}"));
        }
        out
    }
}

/// Belt-and-braces WMP compatibility step: after yt-dlp reports success,
/// remux the produced file with `ffmpeg -c copy -movflags +faststart`
/// so `moov` sits at the front even when yt-dlp's own FixupM4a pass was
/// skipped (missing binary, unexpected ext, or a postprocessor failure).
/// Also embeds clean text-only MP4 tags (`title`, `artist`, and optional
/// `album`/`date`) in the same stream-copy pass — no cover art, no
/// re-encode, and no placeholder values.
/// No-ops when the output isn't an .m4a or ffmpeg isn't available.
fn remux_m4a_faststart(
    output_template: &str,
    title: &str,
    artist: &str,
    album: Option<&str>,
    date: Option<&str>,
    extra: &ExtraTags,
    cancel: Option<&CancelToken>,
    info_json: Option<&std::path::PathBuf>,
) {
    // Merge caller-supplied tags with the single-pass info json (caller
    // values win). The file is ALWAYS deleted here — success, parse
    // failure, or cancel — and only this exact path, so concurrent
    // workers' metadata files are never touched.
    let mut album = album.map(str::to_owned);
    let mut date = date.map(str::to_owned);
    let mut extra = extra.clone();
    if let Some(p) = info_json {
        match std::fs::read_to_string(p) {
            Ok(s) => match serde_json::from_str::<serde_json::Value>(&s) {
                Ok(v) => {
                    let m = parse_resolved_meta(&v);
                    log_remux_diag(&format!(
                        "info.json merged: album={:?} date={:?} track={:?} disc={:?} genre={:?}",
                        m.album.as_deref().unwrap_or(""),
                        m.date.as_deref().unwrap_or(""),
                        m.track_number.as_deref().unwrap_or(""),
                        m.disc_number.as_deref().unwrap_or(""),
                        m.genre.as_deref().unwrap_or("")
                    ));
                    if album.is_none() {
                        album = m.album;
                    }
                    if date.is_none() {
                        date = m.date;
                    }
                    if extra.track.is_none() {
                        extra.track = m.track_number;
                    }
                    if extra.disc.is_none() {
                        extra.disc = m.disc_number;
                    }
                    if extra.genre.is_none() {
                        extra.genre = m.genre;
                    }
                }
                Err(e) => {
                    log_remux_diag(&format!(
                        "info.json PARSE FAILED at {}: {e}",
                        p.display()
                    ));
                }
            },
            Err(e) => {
                log_remux_diag(&format!(
                    "info.json READ FAILED at {}: {e}",
                    p.display()
                ));
            }
        }
        let _ = std::fs::remove_file(p);
    }
    let album = album.as_deref();
    let date = date.as_deref();
    // yt-dlp substituted %(ext)s with the final extension, so the produced
    // file is the template with "%(ext)s" replaced — the callers hand us
    // the raw template, not the resolved path. Only .m4a outputs need the
    // MP4 layout fix.
    const EXT_PLACEHOLDER: &str = "%(ext)s";
    let stem = match output_template.rfind(EXT_PLACEHOLDER) {
        Some(p) => &output_template[..p],
        None => {
            // Already-resolved path (no template marker): use as-is.
            output_template
        }
    };
    // Templates are "<base>.%(ext)s": drop the separator dot so the
    // resolved path is "<base>.m4a", not "<base>..m4a".
    let stem = stem.strip_suffix('.').unwrap_or(stem);
    if stem.rfind('%').is_some() {
        // Unexpected extra template fields — can't locate the produced
        // file reliably.
        log_remux_diag(&format!(
            "skip: template has unexpected fields: {output_template}"
        ));
        return;
    }
    let path = format!("{stem}.m4a");
    if !std::fs::metadata(&path).map(|m| m.is_file()).unwrap_or(false) {
        // The produced file isn't an .m4a (e.g. a fallback format won) or
        // is missing.
        log_remux_diag(&format!("skip: produced file not found: {path}"));
        return;
    }
    let Some(ffmpeg) = locate_ffmpeg() else {
        // Already warned by warn_if_no_ffmpeg.
        log_remux_diag("skip: ffmpeg not found");
        return;
    };
    // Cancelled while downloading: leave the yt-dlp-produced file alone
    // (the caller treats this download as cancelled, not saved) and drop
    // this track's info json.
    if let Some(token) = cancel {
        if token.load(std::sync::atomic::Ordering::Relaxed) {
            log_remux_diag("skip: cancelled before remux");
            if let Some(p) = info_json {
                let _ = std::fs::remove_file(p);
            }
            return;
        }
    }
    let tmp = format!("{stem}.sonora-faststart.m4a");
    let mut command = Command::new(&ffmpeg);
    command.args(["-y", "-i", path.as_str(), "-c", "copy", "-movflags", "+faststart"]);
    if is_usable_tag(title) {
        command.args(["-metadata", &format!("title={}", title.trim())]);
    }
    if is_usable_tag(artist) {
        command.args(["-metadata", &format!("artist={}", artist.trim())]);
        // Windows Explorer's "Album artist" — same value as artist for
        // these text-only tags (Sonora has no separate album-artist field).
        command.args(["-metadata", &format!("album_artist={}", artist.trim())]);
    }
    if let Some(alb) = album.filter(|v| is_usable_tag(v)) {
        command.args(["-metadata", &format!("album={}", alb.trim())]);
    }
    if let Some(yr) = date.filter(|v| is_usable_tag(v)) {
        command.args(["-metadata", &format!("date={}", yr.trim())]);
    }
    if let Some(tr) = extra.track.as_deref().filter(|v| !v.trim().is_empty()) {
        command.args(["-metadata", &format!("track={}", tr.trim())]);
    }
    if let Some(disc) = extra.disc.as_deref().filter(|v| !v.trim().is_empty()) {
        command.args(["-metadata", &format!("disc={}", disc.trim())]);
    }
    if let Some(genre) = extra.genre.as_deref().filter(|v| !v.trim().is_empty()) {
        command.args(["-metadata", &format!("genre={}", genre.trim())]);
    }
    if let Some(comment) = extra.comment.as_deref().filter(|v| !v.trim().is_empty()) {
        command.args(["-metadata", &format!("comment={}", comment.trim())]);
    }
    command.arg(&tmp);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    match command.output() {
        Ok(o) if o.status.success() && std::fs::metadata(&tmp).map(|m| m.len() > 0).unwrap_or(false) => {
            // Cancelled during the tag pass: drop the remuxed temp file
            // instead of promoting a half-tagged result.
            if let Some(token) = cancel {
                if token.load(std::sync::atomic::Ordering::Relaxed) {
                    log_remux_diag("cancelled during remux; temp discarded");
                    let _ = std::fs::remove_file(&tmp);
                    return;
                }
            }
            // Replace the original atomically-enough: rename over it.
            if std::fs::rename(&tmp, &path).is_err() {
                log_remux_diag(&format!("rename failed (file locked?): {path}"));
                let _ = std::fs::remove_file(&tmp);
            }
        }
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr);
            let last = stderr.lines().last().unwrap_or("no stderr");
            log_remux_diag(&format!(
                "ffmpeg exit {:?}: {last}",
                o.status.code()
            ));
            let _ = std::fs::remove_file(&tmp);
        }
        Err(e) => {
            log_remux_diag(&format!("ffmpeg spawn failed: {e}"));
        }
    }
}

/// Append a diagnostic line to %APPDATA%\Sonora\crash.log (same file the
/// panic hook uses) when ffmpeg is not bundled and not on PATH. Without
/// ffmpeg, yt-dlp's FixupM4a remux is skipped silently and downloaded
/// .m4a files keep the fragmented DASH layout that Windows Media Player
/// can't seek (VLC plays them fine) — this makes that failure visible.
fn warn_if_no_ffmpeg() {
    if locate_ffmpeg().is_none() {
        static WARNED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        if WARNED.set(()).is_ok() {
            if let Some(appdata) = std::env::var_os("APPDATA") {
                let dir = std::path::PathBuf::from(appdata).join("Sonora");
                let _ = std::fs::create_dir_all(&dir);
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let entry = format!(
                    "[{ts}] WARNING: ffmpeg.exe not found next to Sonora.exe or on PATH; \
                     yt-dlp's FixupM4a remux will be skipped and downloaded .m4a files may \
                     stall at 0:00 in Windows Media Player. Bundle ffmpeg.exe in dist\\Sonora\\ \
                     to fix.\n"
                );
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join("crash.log"))
                {
                    let _ = f.write_all(entry.as_bytes());
                }
            }
        }
    }
}

/// Append a one-line diagnostic to %APPDATA%\Sonora\crash.log so the
/// faststart/metadata remux can never fail invisibly again (every skip
/// path and ffmpeg failure is recorded with its reason).
fn log_remux_diag(reason: &str) {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let dir = std::path::PathBuf::from(appdata).join("Sonora");
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let entry = format!("[{ts}] remux_m4a_faststart: {reason}\n");
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("crash.log"))
        {
            let _ = f.write_all(entry.as_bytes());
        }
    }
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
#[cfg(not(windows))]
struct FfmpegPcmSource {
    reader: std::process::ChildStdout,
    child: Option<std::process::Child>,
    /// Single leftover i16 from an odd byte read (pipe boundaries).
    pending_byte: Option<u8>,
}

#[cfg(not(windows))]
impl FfmpegPcmSource {
    fn kill(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.child = None;
    }
}

#[cfg(not(windows))]
impl Drop for FfmpegPcmSource {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(not(windows))]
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

#[cfg(not(windows))]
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

#[cfg(not(windows))]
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
        return open_stream_url_chunked(video_id, url, &agent, user_agent, buffer, cache_path);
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
    let url_for_pump = url.to_owned();
    let agent_for_pump = agent.clone();
    std::thread::spawn(move || {
        let mut received = received;
        let mut complete = false;
        let mut rounds_left = STREAM_MAX_RESUME_ROUNDS;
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
                // Short read or transport error mid-stream: try to RESUME
                // instead of silently ending the fill. A fresh open-ended
                // GET with `Range: bytes=<received>-` continues from the
                // exact drop point (capped rounds + backoff); when the
                // budget is exhausted, finish() ends the stream cleanly —
                // the decoder reaches EOF at the buffered end instead of
                // hanging forever.
                Err(_) => {
                    if rounds_left == 0 {
                        break;
                    }
                    rounds_left -= 1;
                    std::thread::sleep(std::time::Duration::from_millis(
                        STREAM_RESUME_BACKOFF_MS
                            << (STREAM_MAX_RESUME_ROUNDS - rounds_left - 1).min(4),
                    ));
                    if buffer_for_pump.is_aborted() {
                        break;
                    }
                    match call_get_with_403_backoff(
                        &agent_for_pump,
                        &range_resume_url(&url_for_pump, received),
                    ) {
                        Ok(resp) => {
                            reader = resp.into_body().into_reader();
                        }
                        // Reconnect failed after its own backoff: give up
                        // this round; the next loop iteration retries if
                        // rounds remain.
                        Err(_) => continue,
                    }
                }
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

/// googlevideo-specific open: fetch the initial probe bytes, then pump the
/// rest in 1 MB `&range=`-chunked GETs on a background thread. `clen` in
/// the URL query caps the final chunk and gives exact EOF; a short chunk
/// (0 bytes or fewer than requested) also ends the stream cleanly.
/// Maximum reconnect rounds for the googlevideo pump when the CDN stalls
/// or drops the connection mid-track. Each round fetches the remaining
/// bytes with a fresh `&range=<offset>-` chunk; rounds are separated by a
/// brief backoff, so a flaky connection heals while a hard failure ends
/// the stream cleanly within ~30 s instead of hanging forever.
const STREAM_MAX_RESUME_ROUNDS: u32 = 5;
/// Backoff between resume rounds (doubles per round: 500ms..8s).
const STREAM_RESUME_BACKOFF_MS: u64 = 500;

/// Outcome of one bounded `&range=` chunk fetch.
enum ChunkFetch {
    /// Full or partial bytes received (`short` = server closed early).
    Ok(usize, Vec<u8>, bool),
    /// HTTP 403: the signed URL's token/budget is dead. No retry against
    /// the same URL can help — the caller must re-resolve.
    Forbidden,
    /// Transient transport failure after the retry budget (can be healed
    /// by resume rounds / backoff).
    Failed,
}

/// Fetch one bounded `&range=` chunk with retries. HTTP 403 returns
/// immediately as `Forbidden` (no point retrying a dead token); other
/// transport errors retry `attempts` times with a short sleep.
fn fetch_stream_chunk(
    agent: &ureq::Agent,
    chunk_url: &str,
    want: usize,
    attempts: u32,
    abort: &std::sync::atomic::AtomicBool,
) -> ChunkFetch {
    use std::io::Read as _;
    for attempt in 0..attempts {
        if abort.load(std::sync::atomic::Ordering::SeqCst) {
            return ChunkFetch::Failed;
        }
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        match agent.get(chunk_url).call() {
            Ok(mut res) => {
                let mut body = Vec::with_capacity(want);
                // read_to_end is bounded by the agent's 15s per-read timeout
                // and the bounded chunk size, so a stalled CDN connection
                // errors out instead of blocking forever.
                match res.body_mut().as_reader().read_to_end(&mut body) {
                    Ok(_) => {
                        let short = body.len() < want;
                        return ChunkFetch::Ok(body.len(), body, short);
                    }
                    Err(_) => continue, // read stalled/errored: retry
                }
            }
            // HTTP 403: the signed URL's token/budget is exhausted. Fail
            // this chunk IMMEDIATELY (single attempt, no backoff) so the
            // pump can switch to a freshly resolved URL instead of burning
            // its resume-round budget against a dead token.
            Err(ureq::Error::StatusCode(403)) => return ChunkFetch::Forbidden,
            Err(_) => continue, // transient network error: retry
        }
    }
    ChunkFetch::Failed
}

fn open_stream_url_chunked(
    video_id: &str,
    url: &str,
    agent: &ureq::Agent,
    user_agent: &str,
    buffer: std::sync::Arc<crate::audio::StreamBuffer>,
    cache_path: std::path::PathBuf,
) -> Result<OpenedStream, String> {
    use std::io::Read as _;

    let total = url_clen(url);

    // Initial fetch: first 256 KB chunk for the format probe plus enough
    // audio that M4A headers and `moov` metadata buffer cleanly. Smaller
    // than the background 1 MB chunks so playback starts sooner; the pump
    // loop resumes from wherever the initial fetch ended.
    const INITIAL_CHUNK: u64 = 256 * 1024;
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

    // Pump the rest: one bounded GET per chunk, pushing into the shared
    // buffer as data arrives (each push wakes the decoder). A dropped or
    // stalled CDN connection resumes with a fresh `&range=<offset>-` GET
    // (capped rounds + backoff) instead of stalling the track forever; a
    // HTTP 403 (dead URL token) switches to a freshly resolved URL.
    let buffer_for_pump = buffer.clone();
    let url = url.to_owned();
    let agent = agent.clone();
    let video_id = video_id.to_owned();
    let user_agent = user_agent.to_owned();
    std::thread::spawn(move || {
        let aborted = std::sync::atomic::AtomicBool::new(false);
        let mut offset = received;
        let mut complete = false;
        let mut rounds_left = STREAM_MAX_RESUME_ROUNDS;
        // HTTP 403 means the signed URL's token/budget is dead. Retrying
        // can't help — instead re-resolve a FRESH URL (full byte budget)
        // and continue from the exact current offset. Capped so a track
        // whose resolves all fail still ends cleanly. The live URL/UA/agent
        // triple is mutable: a re-resolve swaps all three together (the CDN
        // validates the UA family against the client that signed the URL).
        let mut url = url;
        let mut agent = agent;
        let mut re_resolves_left = STREAM_MAX_RE_RESOLVES;
        'pump: loop {
            if buffer_for_pump.is_aborted() {
                aborted.store(true, std::sync::atomic::Ordering::SeqCst);
                break;
            }
            // If clen is known, stop when it's all received.
            if let Some(t) = total {
                if offset >= t {
                    complete = true;
                    break;
                }
            }
            let end = offset + GOOGLEVIDEO_CHUNK - 1;
            let end = total.map(|t| end.min(t - 1)).unwrap_or(end);
            let chunk_url = url_with_range(&url, offset, end);
            let want = (end - offset + 1) as usize;
            match fetch_stream_chunk(&agent, &chunk_url, want, 5, &aborted) {
                // EOF only when clen is known (we've hit `t`); with
                // unknown clen, a short/empty chunk is the end.
                ChunkFetch::Ok(0, _, _) => {
                    if total.is_some() {
                        complete = offset >= total.unwrap();
                    }
                    break;
                }
                ChunkFetch::Ok(n, body, short) => {
                    buffer_for_pump.push(body);
                    offset += n as u64;
                    if total.is_some_and(|t| offset >= t) {
                        complete = true;
                        break;
                    }
                    if short {
                        // Server closed the chunk early (TCP drop / CDN
                        // hiccup): the byte offset is the resume point.
                        // Retry from here with backoff until the round
                        // budget runs out.
                        if rounds_left == 0 {
                            break;
                        }
                        rounds_left -= 1;
                        std::thread::sleep(std::time::Duration::from_millis(
                            STREAM_RESUME_BACKOFF_MS
                                << (STREAM_MAX_RESUME_ROUNDS - rounds_left - 1)
                                    .min(4),
                        ));
                        continue 'pump;
                    }
                }
                ChunkFetch::Forbidden => {
                    // Dead URL token (expired or byte budget spent). Burn
                    // ZERO backoff: re-resolve a fresh URL right away and
                    // continue from the exact current offset — the fresh
                    // URL's ranged GETs start anywhere.
                    if re_resolves_left == 0 {
                        eprintln!("stream: 403 and re-resolve budget exhausted at offset {offset}");
                        break;
                    }
                    re_resolves_left -= 1;
                    eprintln!(
                        "stream: 403 at offset {offset}; re-resolving fresh URL ({re_resolves_left} left)"
                    );
                    match resolve_stream_url_for_pump(&video_id, &user_agent) {
                        Some((new_url, new_ua)) => {
                            url = new_url;
                            // The new URL is signed for a possibly different
                            // UA family; rebuild the agent so the CDN's
                            // UA check stays consistent.
                            agent = stream_agent(&new_ua);
                            continue 'pump;
                        }
                        None => {
                            // Re-resolve failed: brief backoff, then try
                            // again next loop (while budget remains).
                            std::thread::sleep(std::time::Duration::from_millis(
                                STREAM_RESUME_BACKOFF_MS,
                            ));
                            continue 'pump;
                        }
                    }
                }
                // All in-chunk retries failed: the connection is gone.
                // Resume rounds still available? One fresh ranged GET
                // round; otherwise end the stream cleanly (the decoder
                // hits EOF at the buffered end instead of hanging).
                ChunkFetch::Failed => {
                    if rounds_left == 0 {
                        break;
                    }
                    rounds_left -= 1;
                    std::thread::sleep(std::time::Duration::from_millis(
                        STREAM_RESUME_BACKOFF_MS
                            << (STREAM_MAX_RESUME_ROUNDS - rounds_left - 1).min(4),
                    ));
                    continue 'pump;
                }
            }
        }
        buffer_for_pump.finish();
        // Persist only a fully-received, non-aborted stream.
        if complete
            && !buffer_for_pump.is_aborted()
            && total.is_none_or(|t| offset >= t)
        {
            if let Err(e) = std::fs::write(&cache_path, buffer_for_pump.snapshot()) {
                eprintln!("stream: cache write failed: {e}");
            } else {
                enforce_stream_cache_limit(&[cache_path.clone()]);
            }
        }
    });

    let decoder = decoder_over(buffer.clone(), total)?;
    Ok(OpenedStream {
        decoder: Box::new(decoder),
        abort: crate::audio::StreamAbortHandle::new(buffer),
    })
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

/// Size of each `&range=`-chunked GET for googlevideo streams: plain
/// open-ended GETs on YouTube's CDN are throttled to ~27 KB/s, whereas a
/// bounded `&range=` query URL downloads at ~2.4 MB/s.
/// Max re-resolves the playback pump may do when the CDN answers 403
/// (dead URL token). Fresh URLs start with a full byte budget, so one or
/// two heals cover a whole track; beyond that the resolves themselves are
/// failing and the stream ends cleanly.
const STREAM_MAX_RE_RESOLVES: u32 = 2;

/// Re-resolve a fresh stream URL for the pump after a 403. Runs its own
/// yt-dlp invocation (background thread only, CREATE_NO_WINDOW applied by
/// the CommandTemplate). Returns (url, user_agent) or None on failure.
fn resolve_stream_url_for_pump(video_id: &str, fallback_ua: &str) -> Option<(String, String)> {
    let (cmd, _) = locate_ytdlp()?;
    match resolve_stream_url(&cmd, video_id, None) {
        Ok(resolved) => {
            if is_hls_stream_url(&resolved.url) {
                return None;
            }
            Some((resolved.url, resolved.user_agent))
        }
        Err(err) => {
            eprintln!("stream: pump re-resolve failed ({err}); keeping current URL");
            let _ = fallback_ua;
            None
        }
    }
}

const GOOGLEVIDEO_CHUNK: u64 = 512 * 1024;

/// Append `range={start}-{end}` to a googlevideo URL as a query parameter
/// (NOT the HTTP `Range:` header — YouTube's CDN honors the query form at
/// full speed and throttles header-form requests). Uses `&range=` when the
/// URL already has a query string, `?range=` when it doesn't.
fn url_with_range(url: &str, start: u64, end: u64) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}range={start}-{end}")
}

/// Resume URL for the open-ended pump: googlevideo keeps the query-param
/// `&range=` form (open-ended start offset); other hosts get an explicit
/// `Range: bytes=<start>-` header. (`call_get_with_403_backoff` doesn't
/// take headers, so the header variant is applied via a small wrapper.)
fn range_resume_url(url: &str, start: u64) -> String {
    if is_googlevideo_url(url) {
        let sep = if url.contains('?') { '&' } else { '?' };
        format!("{url}{sep}range={start}-")
    } else {
        url.to_owned()
    }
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
/// Cache-sharing prewarm: the URL resolve goes through the app's
/// `PrefetchCache` so a prewarm never duplicates an already-in-flight (or
/// already-fresh) resolve for the same video id — it waits on the shared
/// worker instead. Returns the cached byte count.
pub fn prewarm_stream_audio_cached(
    cmd: &CommandTemplate,
    prefetch: &PrefetchCache,
    video_id: &str,
) -> Result<u64, String> {
    if has_cached_audio(video_id) {
        return Ok(0);
    }
    let resolved = prefetch.resolve(cmd, video_id, std::time::Duration::from_secs(60))?;
    download_to_cache(video_id, &resolved)
}

/// Download a resolved stream fully into the on-disk cache. googlevideo URLs
/// fetch in 1 MB `&range=` chunks (same strategy as playback); other hosts
/// use one streaming GET. Bytes land in a `.part` file and are renamed into
/// place only when complete, so a partial download can never be mistaken for
/// a full cached track.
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
            let end = offset + GOOGLEVIDEO_CHUNK - 1;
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

/// Search official songs (`include_mv = false`, exact existing behavior) or
/// merge official songs + music videos (`include_mv = true`, deduped by video
/// ID with official songs ranked first).
pub fn search_with_videos(
    cmd: &CommandTemplate,
    query: &str,
    limit: u32,
    include_mv: bool,
) -> Result<Vec<Vec<OnlineTrack>>, String> {
    if !include_mv {
        return search(cmd, query, limit);
    }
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
    let mut merged: Vec<OnlineTrack> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    // 1. Official YouTube Music song results first (ranked ahead of MVs).
    let ytm_url = format!("ytmsearch45:{query}");
    if let Ok(stdout) = run_flat_search(cmd, &[&flat_flags[..], &[&ytm_url]].concat()) {
        let mut tracks = finish_search_ex(&convert_print_lines(&stdout), query, false);
        tracks.retain(|t| t.duration_secs > 0 && t.duration_secs <= 900);
        for t in tracks {
            if seen.insert(t.id.clone()) {
                merged.push(t);
            }
        }
    }

    // 2. Plain YouTube search to include music videos / live / OST / covers.
    let yt_url = format!("ytsearch45:{query}");
    if let Ok(stdout) = run_flat_search(cmd, &[&flat_flags[..], &[&yt_url]].concat()) {
        let mut tracks = finish_search_ex(&convert_print_lines(&stdout), query, true);
        tracks.retain(|t| t.duration_secs <= 900);
        for t in tracks {
            if seen.insert(t.id.clone()) {
                merged.push(t);
            }
        }
    }

    if merged.is_empty() {
        return Err("No online results found".to_owned());
    }
    Ok(split_pages(merged, PAGE_SIZE))
}

/// Split a flat track list into `size`-track pages.
fn split_pages(tracks: Vec<OnlineTrack>, size: usize) -> Vec<Vec<OnlineTrack>> {
    tracks.chunks(size).map(|c| c.to_vec()).collect()
}

/// Reassemble yt-dlp `--print` tab-separated lines into the JSON-object
/// shape `parse_search_lines` expects, so both command modes share one
/// parser. Missing fields become empty strings.
pub fn convert_print_lines(text: &str) -> String {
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
/// Download-chain selector that only ever lands a REAL AAC stream in the
/// produced file: `[acodec^=mp4a]` rejects Opus/webm masquerading as m4a,
/// so `--fixup force` + FixupM4a always receive actual AAC and the saved
/// `.m4a` is a valid MPEG-4 audio file Windows Media Player can play.
const FORMAT_AAC_M4A: &str =
    "bestaudio[ext=m4a][acodec^=mp4a]/bestaudio[ext=m4a]/bestaudio/best";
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
    /// Resolve generation: bumped on every foreground track switch. Workers
    /// capture the value at spawn; a worker whose captured value no longer
    /// matches is superseded - its yt-dlp processes are tree-killed mid-run
    /// (via the resolve cancel token) and its result is discarded instead
    /// of competing with the new foreground resolve.
    epoch: std::sync::Arc<std::sync::atomic::AtomicU64>,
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
/// Cap on resolved-URL cache entries (each holds a signed googlevideo
/// URL + UA, ~200 bytes) — 32 far exceeds any realistic queue depth.
const MAX_PREFETCH_ENTRIES: usize = 32;

impl PrefetchCache {
    pub fn new() -> Self {
        Self {
            inner: std::sync::Arc::new(PrefetchShared {
                states: std::sync::Mutex::new(std::collections::HashMap::new()),
                signal: std::sync::Condvar::new(),
                epoch: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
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
        // Capture the resolve generation: if a foreground click bumps the
        // epoch before this worker finishes, its yt-dlp is tree-killed
        // mid-run (cancel token in resolve_stream_url_ex) and the stale
        // result is discarded instead of being published.
        let generation = shared.epoch.load(std::sync::atomic::Ordering::SeqCst);
        let epoch = std::sync::Arc::clone(&shared.epoch);
        std::thread::spawn(move || {
            let result = if fallback {
                resolve_fallback(&cmd, &id, Some((&epoch, generation)))
            } else {
                resolve_stream_url(&cmd, &id, Some((&epoch, generation)))
            };
            let mut states = shared.states.lock().unwrap();
            // Superseded while running: drop the stale result (the entry
            // may already have been replaced by the new click's resolve).
            if shared.epoch.load(std::sync::atomic::Ordering::SeqCst) != generation {
                return;
            }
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


    /// Drop the cached entry (its URL failed at open time, so the next
    /// resolve spawns a fresh worker).
    pub fn invalidate(&self, video_id: &str) {
        let mut states = self.inner.states.lock().unwrap();
        states.remove(video_id);
        self.inner.signal.notify_all();
    }

    /// Bump the resolve generation: every currently-running prefetch
    /// worker is superseded (its yt-dlp processes get tree-killed by the
    /// cancel token inside resolve_stream_url_ex, and its result is
    /// discarded). Called when a foreground track click supersedes any
    /// background resolve work.
    pub fn cancel_inflight(&self) {
        self.inner
            .epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Default for PrefetchCache {
    fn default() -> Self {
        Self::new()
    }
}

pub fn resolve_stream_url(
    cmd: &CommandTemplate,
    video_id: &str,
    cancel: Option<(&std::sync::atomic::AtomicU64, u64)>,
) -> Result<ResolvedStream, String> {
    resolve_stream_url_ex(cmd, video_id, false, cancel)
}

/// Like `resolve_stream_url`, used for a fresh retry when an opened
/// stream fails at open/decode time.
pub fn resolve_fallback(
    cmd: &CommandTemplate,
    video_id: &str,
    cancel: Option<(&std::sync::atomic::AtomicU64, u64)>,
) -> Result<ResolvedStream, String> {
    resolve_stream_url_ex(cmd, video_id, true, cancel)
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
/// Visionos-first timeout: a healthy visionos resolve finishes in 1.7-2.5s
/// standalone. Past this, assume it hung (CDN stall / bot-check) — the
/// process is tree-killed and the QuickJS fallbacks race instead. 4s keeps
/// worst-case click latency near the old sequential chain's first step
/// while staying well under the old concurrent race's contention cost.
const VISIONOS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

fn resolve_stream_url_ex(
    cmd: &CommandTemplate,
    video_id: &str,
    _skip_fast_client: bool,
    cancel: Option<(&std::sync::atomic::AtomicU64, u64)>,
) -> Result<ResolvedStream, String> {
    let url = format!("https://www.youtube.com/watch?v={video_id}");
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

    // Two-phase resolve:
    //   Phase 1 — run ONLY the visionos attempt (no QuickJS runtime needed;
    //     measured 1.7-2.5s standalone). It wins on the vast majority of
    //     tracks, so no other yt-dlp processes are spawned at all.
    //   Phase 2 (only if phase 1 errors, returns nothing usable, or exceeds
    //     VISIONOS_TIMEOUT) — race the default/cookies/bestaudio fallbacks
    //     concurrently WITH QuickJS, first usable result wins.
    // A timed-out visionos process is tree-killed before phase 2 starts, so
    // the fallback never competes with the zombie.
    //
    // Parse one attempt's wait_with_output into a resolve result; shared by
    // both phases.
    fn parse_attempt_output(output: &std::process::Output) -> Result<ResolvedStream, String> {
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first_line = stderr.lines().next().unwrap_or("unknown yt-dlp error");
            return Err(clean_stream_error(first_line));
        }
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        match stdout.lines().last().and_then(parse_resolved_stream_line) {
            None => Err("yt-dlp returned no stream URL".to_owned()),
            Some(resolved) if is_hls_stream_url(&resolved.url) => {
                // HLS manifests can't be played by the progressive pipeline.
                Err("resolved stream is an HLS manifest".to_owned())
            }
            Some(resolved) => Ok(resolved),
        }
    }

    // Run ONE attempt as a spawned child with a timeout, tree-killing it on
    // expiry. `cancel` (when Some) is an epoch token: if its value changes
    // from the captured generation mid-run, the attempt is superseded
    // (another track was clicked) and is tree-killed immediately instead
    // of running to completion and competing with the new click.
    let run_attempt =
        |cmd: &CommandTemplate,
         args: &[String],
         timeout: std::time::Duration,
         cancel: Option<(&std::sync::atomic::AtomicU64, u64)>| {
            let mut command = cmd.command_foreground();
            for arg in args {
                command.arg(arg);
            }
            let mut child = command
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .map_err(|e| format!("cannot run yt-dlp: {e}"))?;
            let deadline = std::time::Instant::now() + timeout;
            // Poll for exit; on timeout or supersede, tree-kill and report.
            loop {
                match child.try_wait() {
                    Ok(Some(_status)) => {
                        let output = child
                            .wait_with_output()
                            .map_err(|e| format!("cannot run yt-dlp: {e}"))?;
                        return parse_attempt_output(&output);
                    }
                    Ok(None) => {
                        if let Some((epoch, generation)) = cancel {
                            if epoch.load(std::sync::atomic::Ordering::SeqCst) != generation {
                                kill_process_tree(&mut child);
                                return Err("resolve superseded by newer click".to_owned());
                            }
                        }
                        if std::time::Instant::now() >= deadline {
                            kill_process_tree(&mut child);
                            return Err("visionos timed out".to_owned());
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    Err(e) => return Err(format!("cannot run yt-dlp: {e}")),
                }
            }
        };

    // PHASE 1: visionos alone (no qjs child, no parallel siblings).
    let visionos_args = {
        let mut args = vec!["-4".to_owned()];
        args.extend(js_runtime_args());
        args.push("--extractor-args".to_owned());
        args.push("youtube:player_client=visionos".to_owned());
        args.extend([
            "-f".to_owned(),
            FORMAT_AUDIO_ONLY_NON_HLS.to_owned(),
            "--no-playlist".to_owned(),
            "--no-warnings".to_owned(),
            "--no-progress".to_owned(),
            "--quiet".to_owned(),
            "--print".to_owned(),
            "%(http_headers.User-Agent)s\t%(url)s".to_owned(),
            url.clone(),
        ]);
        args
    };
    let mut resolved_now = run_attempt(cmd, &visionos_args, VISIONOS_TIMEOUT, cancel);

    // PHASE 2: fallbacks only when visionos failed/timed out.
    if resolved_now.is_err() {
        let mut attempts: Vec<Vec<String>> = Vec::new();
        attempts.push(build_attempt(None, FORMAT_AUDIO_ONLY_NON_HLS, None));
        let cookies_path = find_cookies_file();
        if let Some(ref cookies) = cookies_path {
            attempts.push(build_attempt(Some(cookies), FORMAT_AUDIO_ONLY_NON_HLS, None));
        }
        attempts.push(build_attempt(cookies_path.as_ref(), FORMAT_BESTAUDIO_M4A, None));
        let mut last_err = String::from("unknown yt-dlp error");
        let mut pending: Vec<(usize, std::process::Child, Vec<String>)> = Vec::new();
        for (idx, args) in attempts.into_iter().enumerate() {
            let mut command = cmd.command_foreground();
            for arg in &args {
                command.arg(arg);
            }
            match command.stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
            {
                Ok(child) => pending.push((idx, child, args)),
                Err(e) => last_err = format!("cannot run yt-dlp: {e}"),
            }
        }
        // Reap each fallback child on its own thread: parse its output the
        // moment it exits and deliver (attempt_index, result) over the
        // channel. The children live in an Arc so the post-win killer
        // thread can reach the losers' handles after the reapers took the
        // Vec apart. A still-running loser's handle is tree-killed there;
        // an exited child's kill/wait is a harmless no-op.
        let (tx, rx) = std::sync::mpsc::channel::<(usize, Result<ResolvedStream, String>)>();
        let children: std::sync::Arc<
            std::sync::Mutex<Vec<(usize, Option<std::process::Child>)>>,
        > = std::sync::Arc::new(std::sync::Mutex::new(
            pending
                .drain(..)
                .map(|(i, c, _)| (i, Some(c)))
                .collect(),
        ));
        {
            let children = children.clone();
            let mut entries = children.lock().unwrap();
            for (idx, slot) in entries.iter_mut() {
                let tx = tx.clone();
                let idx = *idx;
                let mut child = slot.take().expect("each reaper takes exactly one child");
                // Supersede check: a fallback child whose resolve's cancel
                // epoch moved on (a newer click) is tree-killed instead of
                // being waited on, so stale fallbacks never compete with
                // the new foreground resolve.
                let superseded = cancel
                    .map(|(epoch, generation)| {
                        epoch.load(std::sync::atomic::Ordering::SeqCst) != generation
                    })
                    .unwrap_or(false);
                if superseded {
                    kill_process_tree(&mut child);
                    continue;
                }
                std::thread::spawn(move || {
                    let result = match child.wait_with_output() {
                        Err(e) => Err(format!("cannot run yt-dlp: {e}")),
                        Ok(output) => parse_attempt_output(&output),
                    };
                    let _ = tx.send((idx, result));
                });
            }
        }
        drop(tx);
        // First USABLE result wins — returned the instant its process exits.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut first_err: Option<String> = None;
        let fallback_now = loop {
            match rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            {
                Ok((_, Ok(resolved))) => break Some(resolved),
                Ok((_, Err(err))) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break None,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break None,
            }
        };
        // Kill + reap whatever is still running on a detached thread: losers
        // must neither block this return nor leak (a plain kill leaves
        // PyInstaller's Python/QuickJS children alive ~18s on Windows).
        {
            let children = children.clone();
            std::thread::spawn(move || {
                let mut entries = children.lock().unwrap();
                for (_, slot) in entries.iter_mut() {
                    if let Some(mut child) = slot.take() {
                        kill_process_tree(&mut child);
                    }
                }
            });
        }
        match fallback_now {
            Some(resolved) => resolved_now = Ok(resolved),
            None => {
                if first_err.is_some() {
                    last_err = first_err.unwrap();
                }
            }
        }
        let _ = last_err;
    }
    resolved_now.map_err(|_| {
        // On total failure prefer the phase-2 error when present; the
        // caller only shows the message, so a generic wrap is fine.
        "stream URL resolution failed".to_owned()
    })
}

/// Kill a yt-dlp process TREE on Windows. `Child::kill()` terminates only
/// the PyInstaller parent, leaving the unpacked Python/QuickJS child
/// running for ~18 s and competing with the next foreground click's
/// resolve. `taskkill /T /F` terminates the whole tree immediately
/// (CREATE_NO_WINDOW so no console flashes); a plain `kill()` fallback
/// covers taskkill-launch failures. The trailing `wait()` reaps the
/// parent in every case.
fn kill_process_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        let mut taskkill = std::process::Command::new("taskkill");
        taskkill.arg("/T").arg("/F").arg("/PID").arg(child.id().to_string());
        use std::os::windows::process::CommandExt;
        taskkill.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let _ = taskkill.output();
    }
    let _ = child.kill();
    let _ = child.wait();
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
    // Walk the WHOLE cache tree: audio blobs at the top level plus any
    // subdirectories (e.g. images/ — artist banner/avatar blobs written by
    // the artist-page disk cache). Everything counts against the same
    // MAX_STREAM_CACHE_BYTES (500 MB) budget; explicitly saved/downloaded
    // library songs live in the user's Music folders, never here, so they
    // can never be evicted.
    let mut files: Vec<(std::path::PathBuf, u64, std::time::SystemTime)> = walkdir::WalkDir::new(&dir)
        .max_depth(3)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            if meta.len() == 0 {
                return None;
            }
            Some((
                e.path().to_path_buf(),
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

// ---------------------------------------------------------------------------
// Artist profile fetching (v3.2.0): a background-only discography lookup
// combining an InnerTube Music search (tracks + artist header metadata)
// with yt-dlp `--dump-json` rows for view counts. Never called from the
// UI thread; results travel through the app's channel into a per-session
// in-memory cache.
// ---------------------------------------------------------------------------

/// One track row of an artist profile: everything the Popular / Albums /
/// Mix views need. Serialized into the on-disk artist cache.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArtistTrack {
    pub track: OnlineTrack,
    /// Compact human view count ("2.4B views"), empty when unknown.
    pub views: String,
    /// Album / release grouping when metadata carries one.
    pub album: Option<String>,
}

/// One resolved artist profile.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ArtistProfileData {
    /// Clean artist name (Topic suffix stripped).
    pub artist: String,
    /// Circular avatar / portrait URL (channel thumbnail), if any.
    pub avatar_url: Option<String>,
    /// Wide banner image URL, if any.
    pub banner_url: Option<String>,
    /// Compact subscriber label ("12.4M subscribers"), empty when unknown.
    pub subscribers: String,
    /// Top tracks (most-viewed first where view counts existed).
    pub top_tracks: Vec<ArtistTrack>,
    /// Distinct album / release names detected across the results.
    pub albums: Vec<String>,
    /// Album / release cards detected via a dedicated playlist search:
    /// title, cover thumbnail URL, and (when parseable) the year.
    pub album_releases: Vec<AlbumRelease>,
}

/// One album / EP / release card for the artist's Albums tab: sourced from
/// a dedicated YouTube playlist search (`--flat-playlist` over
/// `ypsearch`/playlist results), so it works even when every track row of
/// the flat song search carries no album metadata.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AlbumRelease {
    /// Release title as shown on YouTube ("Album - Artist", "Artist - Topic"
    /// style rows are cleaned by the caller).
    pub title: String,
    /// Playlist id — playable via `https://www.youtube.com/playlist?list=<id>`
    /// or yt-dlp flat extraction.
    pub playlist_id: String,
    /// Cover thumbnail URL (largest available).
    pub thumbnail_url: Option<String>,
    /// Year / extra label parsed from the title when present ("2011").
    pub year: Option<String>,
    /// Track count when the row exposes it ("-1" / unknown otherwise).
    pub track_count: Option<u32>,
}

/// Title markers that identify non-song uploads a music search can
/// surface: lyric videos, dance covers/rehearsals, reactions, karaokes,
/// instrumentals, live footage, interviews, promos. Case-insensitive.
/// Title markers that identify non-song uploads a music search can
/// surface: lyric videos, dance covers/rehearsals, reactions, karaokes,
/// parodies, memes, sing-alongs, instrumentals, live footage, interviews,
/// promos. Case-insensitive. ("remix" is excluded too: official album
/// remixes keep appearing via the Albums shelf, and Popular should list
/// the artist's canonical songs.)
const ARTIST_TITLE_BLOCKLIST: [&str; 27] = [
    "lyric video",
    "lyrics",
    "lyric",
    "sing-along",
    "sing along",
    "sing along:",
    "dance",
    "rehearsal",
    "in public",
    "reaction",
    "cover",
    "karaoke",
    "instrumental",
    "behind the scenes",
    "interview",
    "trailer",
    "teaser",
    "fan made",
    "parody",
    "meme",
    "peppa pig",
    // Music videos (v3.2.0 Popular lists songs only): the InnerTube Songs
    // shelf is the primary source, but yt-dlp fallback rows and leftover
    // search merges can still carry them.
    "official video",
    "official hd video",
    "official music video",
    "music video",
    "official visualiser",
    "visualizer",
];

/// True when a track title carries a non-song marker (see blocklist). The
/// marker can be bracketed ("(Sing-Along)", "[Dance Version]") or plain.
pub fn is_non_song_title(title: &str) -> bool {
    let lower = title.to_lowercase();
    if ARTIST_TITLE_BLOCKLIST.iter().any(|m| lower.contains(m)) {
        return true;
    }
    // Bracketed MV markers: "(mv)", "[mv]", "(M/V)", "[M/V]".
    if lower.contains("(mv)") || lower.contains("[mv]") || lower.contains("(m/v)") || lower.contains("[m/v]") {
        return true;
    }
    // Meme comparison uploads: "<Song>" vs CATS / vs DOGS / "but it's...".
    if lower.contains(" vs ") || lower.contains("but it's") {
        return true;
    }
    // Bare "live" (music videos, live versions) — but not inside words
    // like "alive"/"live in" song titles handled by the caller's explicit
    // "live at" marker; a standalone "live" token is the giveaway.
    lower.split_whitespace().any(|w| {
        let w = w.trim_matches(|c: char| !c.is_alphanumeric());
        w == "live"
    })
}

/// "947123456" -> "947.1M views"; 0/absent -> "". Compact SI-style suffix
/// matching YouTube's own formatting.
pub fn format_compact_views(n: u64) -> String {
    if n == 0 {
        return String::new();
    }
    let (value, suffix) = if n >= 1_000_000_000 {
        (n as f64 / 1_000_000_000.0, "B")
    } else if n >= 1_000_000 {
        (n as f64 / 1_000_000.0, "M")
    } else if n >= 1_000 {
        (n as f64 / 1_000.0, "K")
    } else {
        (n as f64, "")
    };
    let text = if value >= 100.0 || suffix.is_empty() {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    };
    format!("{text}{suffix} views")
}

/// Fetch a playlist's tracks via yt-dlp flat extraction (background only).
/// Returns playable OnlineTrack rows for an album/release card click.
pub fn fetch_playlist_tracks(cmd: &CommandTemplate, playlist_id: &str) -> Vec<OnlineTrack> {
    let url = format!("https://www.youtube.com/playlist?list={playlist_id}");
    let Ok(text) = run_flat_search(
        cmd,
        &[
            "--flat-playlist",
            "--print",
            "%(id)s	%(title)s	%(channel,uploader|Unknown Artist)s	%(duration)s",
            &url,
        ],
    ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in convert_print_lines(&text).lines() {
        let line = line.trim();
        if line.is_empty() || !line.starts_with('{') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let id = value.get("id").and_then(|v| v.as_str()).unwrap_or_default();
        if id.len() != 11 {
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
        let channel = clean_topic_artist(&raw_channel);
        let duration_secs = extract_duration(&value);
        out.push(OnlineTrack {
            id: id.to_owned(),
            title,
            channel,
            raw_channel,
            duration_secs,
            thumbnail_url: None,
        });
    }
    out
}

/// Parse a compact subscriber text like "12.4M" out of InnerTube's
/// subscriberCountText ("12.4M subscribers"); empty when absent.
fn parse_subscriber_label(text: &str) -> String {
    let first = text.split_whitespace().next().unwrap_or("").to_owned();
    first
}

/// Extract a channel avatar / banner URL: walks every `avatar` /
/// `thumbnailRenderer` style object for the largest thumbnail entry.
fn largest_thumbnail(value: &serde_json::Value) -> Option<String> {
    value
        .as_object()?
        .values()
        .filter_map(|v| {
            v.pointer("/thumbnails")
                .or_else(|| v.pointer("/image/thumbnails"))
                .and_then(|t| t.as_array())
        })
        .flatten()
        .filter_map(|t| {
            let url = t.get("url")?.as_str()?;
            let width = t.get("width").and_then(|w| w.as_u64()).unwrap_or(0);
            Some((width, url.to_owned()))
        })
        .max_by_key(|(w, _)| *w)
        .map(|(_, url)| url)
}

/// Fetch a full artist profile for `artist_name`. BLOCKING (InnerTube HTTPS
/// + one yt-dlp search for view counts); background thread ONLY. All
/// failures degrade gracefully — a partial profile (e.g. tracks without a
/// banner) is still returned.
/// Fetch the artist's album / release cards via ONE fast flat search
/// (`ytsearch8:<artist> full album`, `--flat-playlist --dump-json`):
/// playlist/album entries carry their own id + title + thumbnail, so no
/// per-album yt-dlp processes are spawned at all. Hard 12s timeout means
/// the Albums tab always settles — either releases render or the clean
/// "No albums found." empty state shows — never stuck loading.
pub fn fetch_artist_albums(
    cmd: &CommandTemplate,
    artist_name: &str,
) -> Result<Vec<AlbumRelease>, String> {
    let artist = clean_topic_artist(artist_name);
    // PRIMARY: InnerTube artist browse — the artist's own Albums / Singles
    // & EPs shelves carry real YT Music album cards (browseId MPREb_...,
    // cover art, year). The yt-dlp ytsearch fallback returns YouTube
    // videos/mixes, which is why Charlie Puth previously showed "No albums
    // found".
    if let Ok((browse_id, _avatar)) = innertube_artist_browse_id(&artist) {
        if let Ok(data) = innertube_artist_browse(&browse_id, &artist, None, None) {
            if !data.album_releases.is_empty() {
                return Ok(data.album_releases);
            }
        }
    }
    let mut out: Vec<AlbumRelease> = Vec::new();
    // JSON per line: playlist rows expose playlist ids + thumbnails.
    // Errors are REPORTED (not silently swallowed as an empty list) so the
    // UI can distinguish a failed fetch from a genuine zero-album artist.
    let text = run_flat_search_timeout(
        cmd,
        &[
            "--flat-playlist",
            "--dump-json",
            "--no-warnings",
            &format!("ytsearch8:\"{artist}\" full album"),
        ],
        12,
    )?;
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        // Playlist rows: "_type":"playlist" with an id that is NOT a video
        // id (album/browse ids are longer than 11 chars).
        let id = value.get("id").and_then(|v| v.as_str()).unwrap_or("").to_owned();
        let is_playlist = value.get("_type").and_then(|v| v.as_str()) == Some("playlist")
            || (id.len() > 11 && value.get("playlist_count").is_some());
        if !is_playlist || id.len() < 12 || id.len() == 11 {
            continue;
        }
        let raw_title = value
            .get("title")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_owned();
        if raw_title.is_empty() {
            continue;
        }
        // NOTE: album titles frequently do NOT contain the artist name
        // ("Nine Track Mind" by Charlie Puth), so requiring artist
        // containment here dropped every album and cached an empty list.
        // The ytsearch query is already scoped to the artist; only the
        // compilation/tribute filters below weed out junk.
        let thumbnail_url = value
            .pointer("/thumbnails/0/url")
            .or_else(|| value.pointer("/thumbnail/url"))
            .and_then(|u| u.as_str())
            .map(str::to_owned);
        let track_count = value
            .get("playlist_count")
            .and_then(|c| c.as_u64())
            .map(|c| c as u32)
            .filter(|n| *n > 1);
        // Clean display title: drop "<Artist> - " duplication and a
        // trailing "(1999)"-style year into the year field.
        let mut title = clean_topic_artist(&raw_title);
        let prefix = format!("{artist} - ");
        if title.to_lowercase().starts_with(&prefix.to_lowercase()) {
            title = title[prefix.len()..].trim().to_owned();
        }
        let title_year = title
            .trim_end_matches(')')
            .rsplit_once('(')
            .and_then(|(rest, y)| {
                let y = y.trim();
                if y.len() == 4 && y.chars().all(|c| c.is_ascii_digit()) {
                    Some((rest.trim().to_owned(), y.to_owned()))
                } else {
                    None
                }
            });
        let mut year: Option<String> = None;
        if let Some((t, y)) = title_year {
            title = t;
            year = Some(y);
        }
        title = title.trim().to_owned();
        if title.is_empty() || title.len() > 80 {
            continue;
        }
        // Skip obvious compilation / tribute / karaoke sets.
        let lower = title.to_lowercase();
        let is_compilation = lower.contains("tribute")
            || lower.contains("karaoke")
            || lower.contains("compilation")
            || lower.contains("babies go")
            || lower.contains("lullaby")
            || lower.contains("covers")
            || lower.contains("various artists");
        if is_compilation {
            continue;
        }
        if !out.iter().any(|r| r.title.eq_ignore_ascii_case(&title)) {
            out.push(AlbumRelease {
                title,
                playlist_id: id,
                thumbnail_url,
                year,
                track_count,
            });
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// InnerTube artist browse (v3.2.0): the PRIMARY source for artist avatar,
// banner, Popular songs, and album/release shelves. Direct HTTPS POSTs to
// YouTube Music's public InnerTube endpoint (WEB_REMIX client) — no yt-dlp
// processes, a few hundred ms per call. yt-dlp remains a silent fallback.
// ---------------------------------------------------------------------------

/// URL-encoded search-filter params for the YouTube Music "Artists" shelf.
/// (The same base64 params family as the Songs filter; 4gMQ refers to the
/// artist results type in the WEB_REMIX search params grammar. Tried first
/// with the Artists filter, then without params.)
const PARAMS_ARTISTS_ENCODED: &str = "EgWKAQIgAWoKEAMQBBAJEAoQBQ%3D%3D";
const PARAMS_ARTISTS_LITERAL: &str = "EgWKAQIgAWoKEAMQBBAJEAoQBQ==";

/// Search YouTube Music with the Artists filter; returns the best-matching
/// artist `browseId` (the top artist card whose name matches the requested
/// artist — never a random unrelated channel).
/// Resolved artist identity from the Artists-filter search:
/// (browseId, card avatar URL from the search page).
fn innertube_artist_browse_id(query: &str) -> Result<(String, Option<String>), String> {
    const ENDPOINT: &str = "https://music.youtube.com/youtubei/v1/search?prettyPrint=false";
    let attempts = [
        Some(PARAMS_ARTISTS_ENCODED),
        Some(PARAMS_ARTISTS_LITERAL),
        None,
    ];
    let artist_norm = normalize_artist_match(query);
    let mut last_err = String::from("no artists results");
    for params in attempts {
        let mut body = serde_json::json!({
            "context": innertube_client_context(),
            "query": query,
        });
        if let Some(p) = params {
            body["params"] = serde_json::json!(p);
        }
        let value = match innertube_post(ENDPOINT, body) {
            Ok(v) => v,
            Err(e) => {
                last_err = e;
                continue;
            }
        };
        // Artist cards: musicCardShelfRenderer (top artist result) with a
        // browseId navigation endpoint, plus musicResponsiveListItemRenderer
        // rows in an artist shelf.
        let mut candidates: Vec<(String, String, Option<String>)> =
            Vec::new(); // (browseId, name, avatar url)
        if let Some(card) = value
            .pointer("/contents/tabbedSearchResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicCardShelfRenderer")
        {
            let id = card
                .pointer("/title/runs/0/navigationEndpoint/browseEndpoint/browseId")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let name = card
                .pointer("/title/runs/0/text")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            // Card thumbnail: squareLayout primary thumbnail (the artist
            // portrait on the top-artist card).
            // Prefer the most-SQUARE entry of the card's thumbnail list
            // (the artist portrait, not a wide crop).
            let avatar = card
                .pointer("/thumbnail/contentThumbnailRenderer/image/thumbnails")
                .or_else(|| card.pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails"))
                .and_then(|v| v.as_array())
                .and_then(|list| {
                    list.iter()
                        .filter_map(|t| {
                            let url = t.get("url").and_then(|u| u.as_str())?;
                            let w = t.get("width").and_then(|w| w.as_u64()).unwrap_or(0);
                            let h = t.get("height").and_then(|h| h.as_u64()).unwrap_or(0);
                            // Square-ness score: smaller |w-h| wins.
                            Some(((w as i64 - h as i64).abs(), url.to_owned()))
                        })
                        .min_by_key(|(diff, _)| *diff)
                        .map(|(_, url)| url)
                });
            if !id.is_empty() {
                candidates.push((id.to_owned(), name.to_owned(), avatar));
            }
        }
        if let Some(contents) = value
            .pointer("/contents/tabbedSearchResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents")
            .and_then(|v| v.as_array())
        {
            for section in contents {
                let shelf_rows = section
                    .pointer("/musicShelfRenderer/contents")
                    .or_else(|| section.pointer("/musicCarouselShelfRenderer/contents"))
                    .and_then(|v| v.as_array());
                if let Some(rows) = shelf_rows {
                    for row in rows {
                        let id = row
                            .pointer("/musicResponsiveListItemRenderer/navigationEndpoint/browseEndpoint/browseId")
                            .or_else(|| {
                                row.pointer("/musicTwoRowItemRenderer/navigationEndpoint/browseEndpoint/browseId")
                            })
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let name = row
                            .pointer("/musicResponsiveListItemRenderer/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/text")
                            .or_else(|| {
                                row.pointer("/musicTwoRowItemRenderer/title/runs/0/text")
                            })
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if !id.is_empty() && id.starts_with("UC") {
                            candidates.push((id.to_owned(), name.to_owned(), None));
                        }
                    }
                }
            }
        }
        // Identity gate: the candidate's name must closely match the
        // requested artist (normalized alphanumerics containment).
        for (id, name, avatar) in candidates {
            let name_norm = normalize_artist_match(&clean_topic_artist(&name));
            if !name_norm.is_empty()
                && !artist_norm.is_empty()
                && (name_norm == artist_norm
                    || name_norm.contains(&artist_norm)
                    || artist_norm.contains(&name_norm))
            {
                return Ok((id, avatar));
            }
        }
        last_err = "no matching artist card".to_owned();
    }
    Err(last_err)
}

/// Fetch the artist's full YouTube Music page (`/browse` with the artist
/// browseId) and parse EVERYTHING the profile needs:
/// - header avatar (square thumbnails) + banner + subscriber count
/// - the official Songs shelf -> Popular tracks (only real songs)
/// - the Albums / Singles & EPs shelves -> release cards
/// Returns the fully-populated ArtistProfileData.
fn innertube_artist_browse(
    browse_id: &str,
    artist: &str,
    search_avatar_url: Option<String>,
    mut on_header: Option<&mut dyn FnMut(ArtistProfileData)>,
) -> Result<ArtistProfileData, String> {
    const ENDPOINT: &str = "https://music.youtube.com/youtubei/v1/browse?prettyPrint=false";
    let body = serde_json::json!({
        "context": innertube_client_context(),
        "browseId": browse_id,
    });
    let value = innertube_post(ENDPOINT, body)?;
    let artist_norm = normalize_artist_match(artist);

    let mut data = ArtistProfileData {
        artist: artist.to_owned(),
        ..Default::default()
    };

    // --- Header: avatar / banner / subscribers ---------------------------
    // Header shapes: musicImmersiveHeaderRenderer (artist page) and
    // musicVisualHeaderRenderer. Thumbnails live under
    // thumbnail/musicThumbnailRenderer/thumbnail/thumbnails and under
    // foregroundThumbnailRenderer for the wide banner.
    let header = value
        .pointer("/header/musicImmersiveHeaderRenderer")
        .or_else(|| value.pointer("/header/musicVisualHeaderRenderer"))
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    if !header.is_null() {
        // Square avatar: sweep EVERY header thumbnail path — immersive and
        // visual headers nest the square avatar in different places.
        let mut best_avatar: Option<(u64, String)> = None;
        for path in [
            "/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails",
            "/thumbnail/musicThumbnailRenderer/thumbnails",
            "/thumbnail/contentThumbnailRenderer/image/thumbnails",
            "/foregroundThumbnail/musicThumbnailRenderer/thumbnails",
            "/foregroundThumbnail/musicThumbnailRenderer/thumbnail/thumbnails",
        ] {
            if let Some(list) = header.pointer(path).and_then(|v| v.as_array()) {
                for t in list {
                    let url = t.get("url").and_then(|u| u.as_str()).unwrap_or("");
                    let w = t.get("width").and_then(|w| w.as_u64()).unwrap_or(0);
                    let h = t.get("height").and_then(|h| h.as_u64()).unwrap_or(0);
                    // Only square-ish thumbs (the avatar), never banner crops.
                    if url.contains("fcrop64") || (w > 0 && h > 0 && w * 5 > h * 7) {
                        continue;
                    }
                    if best_avatar.as_ref().map(|(bw, _)| w > *bw).unwrap_or(true) {
                        best_avatar = Some((w, url.to_owned()));
                    }
                }
            }
        }
        // Wide banner: every banner-shaped path (wide thumbs, banner-crop
        // URLs, foreground strips) — pick the largest.
        let mut best_banner: Option<(u64, String)> = None;
        for path in [
            "/foregroundThumbnailRenderer/musicThumbnailRenderer/thumbnail/thumbnails",
            "/foregroundThumbnailRenderer/thumbnail/thumbnails",
            "/backgroundThumbnailRenderer/musicThumbnailRenderer/thumbnail/thumbnails",
            "/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails",
            "/thumbnail/musicThumbnailRenderer/thumbnails",
        ] {
            if let Some(list) = header.pointer(path).and_then(|v| v.as_array()) {
                for t in list {
                    let url = t.get("url").and_then(|u| u.as_str()).unwrap_or("");
                    let w = t.get("width").and_then(|w| w.as_u64()).unwrap_or(0);
                    let h = t.get("height").and_then(|h| h.as_u64()).unwrap_or(0);
                    // Banner-shaped: wide aspect OR the fcrop64 banner crop.
                    let is_wide = (h == 0 && w > 0) || (h > 0 && w * 5 > h * 7);
                    let is_banner_crop = url.contains("fcrop64");
                    if !is_wide && !is_banner_crop {
                        continue;
                    }
                    if best_banner.as_ref().map(|(bw, _)| w > *bw).unwrap_or(true) {
                        best_banner = Some((w, url.to_owned()));
                    }
                }
            }
        }
        // Banner: store the LARGEST-width entry (thumbnails arrays are
        // ascending; max_by width is explicit) rewritten to the crisp hero
        // resolution so it never grabs a tiny thumbnail.
        if let Some((_, burl)) = best_banner.as_ref() {
            data.banner_url = hero_banner_url(burl);
        }
        // Square/portrait avatar: the header's foregroundThumbnail (visual
        // header pages) — the highest-trust in-page source.
        if let Some((_, url)) = best_avatar {
            data.avatar_url = Some(url);
        }

        let mut best_banner: Option<(u64, String)> = None;
        for path in [
            "/foregroundThumbnailRenderer/musicThumbnailRenderer/thumbnail/thumbnails",
            "/foregroundThumbnailRenderer/thumbnail/thumbnails",
            "/backgroundThumbnailRenderer/musicThumbnailRenderer/thumbnail/thumbnails",
            "/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails",
            "/thumbnail/musicThumbnailRenderer/thumbnails",
        ] {
            if let Some(list) = header.pointer(path).and_then(|v| v.as_array()) {
                for t in list {
                    let url = t.get("url").and_then(|u| u.as_str()).unwrap_or("");
                    let w = t.get("width").and_then(|w| w.as_u64()).unwrap_or(0);
                    let h = t.get("height").and_then(|h| h.as_u64()).unwrap_or(0);
                    // Banner-shaped: wide aspect OR the fcrop64 banner crop.
                    let is_wide = (h == 0 && w > 0) || (h > 0 && w * 5 > h * 7);
                    let is_banner_crop = url.contains("fcrop64");
                    if !is_wide && !is_banner_crop {
                        continue;
                    }
                    if best_banner.as_ref().map(|(bw, _)| w > *bw).unwrap_or(true) {
                        best_banner = Some((w, url.to_owned()));
                    }
                }
            }
        }
        if let Some((_, url)) = best_banner {
            // Keep the RAW API banner URL: it carries YouTube's own banner
            // crop params (fcrop64 / pre-framed variants) that already
            // frame the artist's heads near the top with full chins
            // visible. Forcing the flat =w1600-h660-l90-rj resample here
            // throws that framing away and re-introduces the source
            // image's empty headroom (top-anchored UV then cuts the chins
            // instead). Disk cache keys on the URL, so the raw variant is
            // cached under <stream-cache>/images/ as before.
            data.banner_url = Some(url);
        }
        // Subscriber count.
        let subs = header
            .pointer("/subscriptionButton/subscribeButtonRenderer/subscriberCountText/simpleText")
            .or_else(|| header.pointer("/subscriptionButton/subscribeButtonRenderer/subscriberCountText/runs/0/text"))
            .and_then(|v| v.as_str())
            .map(parse_subscriber_label)
            .unwrap_or_default();
        if !subs.is_empty() {
            data.subscribers = subs;
        }
    }

    // --- Shelf walk: Songs shelf + Albums / Singles & EPs carousels -------
    let shelves = value
        .pointer("/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents")
        .or_else(|| {
            // Two-column artist pages nest shelves under secondaryContents.
            value.pointer("/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer/contents")
        })
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut seen_ids = std::collections::HashSet::new();
    // (browseId, params) of the Songs shelf's "full list" continuation —
    // the preview shelf shows ~5 songs; the bottom endpoint fetches all.
    let mut songs_full: Option<(String, String)> = None;
    for section in &shelves {
        // Songs: musicShelfRenderer with a Songs title.
        if let Some(shelf) = section.get("musicShelfRenderer") {
            let shelf_title = shelf
                .pointer("/title/runs/0/text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            if shelf_title.contains("song") || shelf_title.contains("popular") {
                // Grab the full-list endpoint FIRST (bottom of the shelf or
                // the title's own navigation endpoint).
                let bottom = shelf
                    .pointer("/bottomEndpoint/browseEndpoint")
                    .or_else(|| {
                        shelf.pointer("/title/runs/0/navigationEndpoint/browseEndpoint")
                    });
                if let Some(ep) = bottom {
                    let bid = ep.get("browseId").and_then(|v| v.as_str()).unwrap_or("");
                    let prm = ep.get("params").and_then(|v| v.as_str()).unwrap_or("");
                    if !bid.is_empty() {
                        songs_full = Some((bid.to_owned(), prm.to_owned()));
                    }
                }
                if let Some(rows) = shelf.get("contents").and_then(|v| v.as_array()) {
                    for row in rows {
                        if let Some(r) = row.get("musicResponsiveListItemRenderer") {
                            if let Some(mut track) = parse_row_into_track(r) {
                                // Songs shelf only: strip MVs/lyric/fan
                                // uploads that occasionally surface.
                                if is_non_song_title(&track.title) {
                                    continue;
                                }
                                // Prefer shelf artist (the page's artist).
                                if track.channel == "Unknown artist" || track.channel.is_empty() {
                                    track.channel = artist.to_owned();
                                    track.raw_channel = artist.to_owned();
                                }
                                if seen_ids.insert(track.id.clone()) {
                                    data.top_tracks.push(ArtistTrack {
                                        track,
                                        views: String::new(),
                                        album: None,
                                    });
                                }
                            }
                        }
                    }
                }
                continue;
            }
        }
        // Albums / Singles & EPs: musicCarouselShelfRenderer of
        // musicTwoRowItemRenderer cells with album browse ids (MPREb...).
        if let Some(carousel) = section.get("musicCarouselShelfRenderer") {
            let shelf_title = carousel
                .pointer("/header/musicCarouselShelfBasicHeaderRenderer/title/runs/0/text")
                .or_else(|| carousel.pointer("/header/title/runs/0/text"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            let is_release_shelf = shelf_title.contains("album")
                || shelf_title.contains("single")
                || shelf_title.contains("ep");
            if !is_release_shelf {
                continue;
            }
            if let Some(cells) = carousel.get("contents").and_then(|v| v.as_array()) {
                for cell in cells {
                    let item = cell
                        .get("musicTwoRowItemRenderer")
                        .or_else(|| cell.get("musicResponsiveListItemRenderer"));
                    let Some(item) = item else { continue };
                    let id = item
                        .pointer("/navigationEndpoint/browseEndpoint/browseId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if !id.starts_with("MPREb") {
                        continue;
                    }
                    let raw_title = item
                        .pointer("/title/runs/0/text")
                        .or_else(|| {
                            item.pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/text")
                        })
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_owned();
                    if raw_title.is_empty() {
                        continue;
                    }
                    // Subtitle: "Album • 1995" / "EP • 2010" / "Single • 2020".
                    let subtitle = item
                        .pointer("/subtitle/runs")
                        .and_then(|v| v.as_array())
                        .map(|runs| {
                            runs.iter()
                                .filter_map(|r| r.get("text").and_then(|t| t.as_str()))
                                .collect::<Vec<_>>()
                                .join("")
                        })
                        .unwrap_or_default();
                    let year = subtitle
                        .split_whitespace()
                        .find(|w| {
                            let w = w.trim_end_matches(|c: char| !c.is_ascii_digit());
                            w.len() == 4
                                && w.chars().all(|c| c.is_ascii_digit())
                                && w.parse::<u32>()
                                    .map(|y| (1900..2100).contains(&y))
                                    .unwrap_or(false)
                        })
                        .map(str::to_owned);
                    let thumbnail_url = item
                        .pointer("/thumbnailRenderer/musicThumbnailRenderer/thumbnail/thumbnails")
                        .or_else(|| item.pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails"))
                        .and_then(|v| v.as_array())
                        .and_then(|list| list.last())
                        .and_then(|t| t.get("url"))
                        .and_then(|u| u.as_str())
                        .map(str::to_owned);
                    if !data
                        .album_releases
                        .iter()
                        .any(|r| r.playlist_id == id)
                    {
                        data.album_releases.push(AlbumRelease {
                            title: raw_title,
                            playlist_id: id.to_owned(),
                            thumbnail_url,
                            year,
                            track_count: None,
                        });
                    }
                }
            }
        }
    }
    // Full Songs list: the /browse Songs shelf is a ~5-row PREVIEW. Follow
    // its bottomEndpoint (browseId + params) with one more /browse POST to
    // pull the complete official songs list (50-100+ tracks). No bottom
    // endpoint (or too few rows) -> fall back to one InnerTube
    // Songs-filter search.
    //
    // STAGED LOAD: the header (banner / avatar / subscribers) and the
    // Popular preview rows are ALREADY parsed at this point. When
    // `on_header` is Some, it is called HERE — before the sequential
    // continuation POST — so the UI can render the hero and preview rows
    // while stage 2 runs in the background. When None, behavior is
    // identical to the old monolithic fetch (used by tests / other
    // callers).
    if let Some(on_header) = &mut on_header {
        on_header(data.clone());
    }
    if songs_full.is_some() || data.top_tracks.len() < 15 {
        const BROWSE_ENDPOINT: &str =
            "https://music.youtube.com/youtubei/v1/browse?prettyPrint=false";
        const SEARCH_ENDPOINT: &str =
            "https://music.youtube.com/youtubei/v1/search?prettyPrint=false";
        let mut full_rows: Vec<serde_json::Value> = Vec::new();
        if let Some((bid, prm)) = &songs_full {
            let mut body = serde_json::json!({
                "context": innertube_client_context(),
                "browseId": bid,
            });
            if !prm.is_empty() {
                body["params"] = serde_json::json!(prm);
            }
            if let Ok(full) = innertube_post(BROWSE_ENDPOINT, body) {
                let paths = [
                    "/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents",
                    "/contents/sectionListRenderer/contents",
                ];
                for path in paths {
                    if let Some(sections) = full.pointer(path).and_then(|v| v.as_array()) {
                        for section in sections {
                            if let Some(rows) = section
                                .pointer("/musicShelfRenderer/contents")
                                .and_then(|v| v.as_array())
                            {
                                full_rows.extend(rows.clone());
                            }
                        }
                    }
                    if !full_rows.is_empty() {
                        break;
                    }
                }
            }
        }
        if full_rows.is_empty() {
            // Fallback: one Songs-filter search for the artist (the same
            // params the app's song search uses).
            let body = serde_json::json!({
                "context": innertube_client_context(),
                "query": artist,
                "params": "EgWKAQIIAWoKEAMQBBAJEAoQBQ%3D%3D",
            });
            if let Ok(full) = innertube_post(SEARCH_ENDPOINT, body) {
                if let Some(sections) = full
                    .pointer("/contents/tabbedSearchResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents")
                    .and_then(|v| v.as_array())
                {
                    for section in sections {
                        if let Some(rows) = section
                            .pointer("/musicShelfRenderer/contents")
                            .and_then(|v| v.as_array())
                        {
                            full_rows.extend(rows.clone());
                        }
                    }
                }
            }
        }
        // The preview shelf's first ~5 rows often omit durations while the
        // full Songs list has them. Index the full list first (by videoId
        // and normalized title), then merge: preview rows with duration 0
        // are backfilled from the full-list entry before dedup.
        let mut full_by_id: std::collections::HashMap<String, OnlineTrack> =
            std::collections::HashMap::new();
        let mut full_by_title: std::collections::HashMap<String, OnlineTrack> =
            std::collections::HashMap::new();
        for row in &full_rows {
            let Some(r) = row.get("musicResponsiveListItemRenderer") else {
                continue;
            };
            if let Some(t) = parse_row_into_track(r) {
                full_by_id.insert(t.id.clone(), t.clone());
                full_by_title
                    .entry(t.title.to_lowercase())
                    .or_insert(t);
            }
        }
        // Backfill preview rows missing durations.
        for row in data.top_tracks.iter_mut() {
            if row.track.duration_secs == 0 {
                if let Some(full) = full_by_id.get(&row.track.id) {
                    row.track.duration_secs = full.duration_secs;
                } else if let Some(full) =
                    full_by_title.get(&row.track.title.to_lowercase())
                {
                    row.track.duration_secs = full.duration_secs;
                }
            }
        }
        // Merge the full list into top_tracks (dedup by id; skip rows the
        // preview already has — including backfilled ones — so ordering
        // and durations come from the richest source).
        for row in &full_rows {
            let Some(r) = row.get("musicResponsiveListItemRenderer") else {
                continue;
            };
            if let Some(mut track) = parse_row_into_track(r) {
                if is_non_song_title(&track.title) {
                    continue;
                }
                if track.channel == "Unknown artist" || track.channel.is_empty() {
                    track.channel = artist.to_owned();
                    track.raw_channel = artist.to_owned();
                }
                if seen_ids.insert(track.id.clone()) {
                    data.top_tracks.push(ArtistTrack {
                        track,
                        views: String::new(),
                        album: None,
                    });
                }
            }
        }
    }
    // Final safety: any remaining duration == 0 rows fall back to the
    // normalized (title, artist) match against sibling rows.
    {
        let known: Vec<(String, u32)> = data
            .top_tracks
            .iter()
            .filter(|r| r.track.duration_secs > 0)
            .map(|r| (r.track.title.to_lowercase(), r.track.duration_secs))
            .collect();
        for row in data.top_tracks.iter_mut() {
            if row.track.duration_secs == 0 {
                let key = row.track.title.to_lowercase();
                if let Some((_, dur)) =
                    known.iter().find(|(t, _)| *t == key)
                {
                    row.track.duration_secs = *dur;
                }
            }
        }
    }
    // Avatar fallback chain (in priority order):
    //   1. in-page header foregroundThumbnail (handled above),
    //   2. the SQUARE thumbnail from the initial Artists /search result,
    //   3. the banner URL rewritten into a square face-centered crop
    //      (=w400-h400-p-l90-rj) — never the raw wide banner.
    if data.avatar_url.is_none() {
        if let Some(url) = &search_avatar_url {
            data.avatar_url = Some(url.clone());
        } else if let Some(banner) = &data.banner_url {
            data.avatar_url = square_googleusercontent_url(banner);
        }
    }
    let _ = artist_norm;
    Ok(data)
}

/// Rewrite a Googleusercontent image URL into a square crop request:
/// everything after the image id is replaced with `=w400-h400-p-l90-rj`
/// (400x400 center-cropped portrait). Non-Googleusercontent URLs are
/// returned unchanged (already usable).
/// Rewrite a Googleusercontent banner URL to a crisp hero resolution:
/// everything after the image id is replaced with `=w1600-h660-l90-rj`
/// (1600x660, JPEG q90). Non-Googleusercontent URLs are returned as-is.
fn hero_banner_url(url: &str) -> Option<String> {
    if url.contains("googleusercontent.com") {
        let base = url.split('=').next().unwrap_or(url);
        // Full 1600x660 hero resample: no CDN smart-crop (-p), so the
        // banner's own headroom stays intact and the top-anchor UV crop
        // never slices the artist's head.
        Some(format!("{base}=w1600-h660-l90-rj"))
    } else {
        Some(url.to_owned())
    }
}

fn square_googleusercontent_url(url: &str) -> Option<String> {
    if url.contains("googleusercontent.com") {
        // The image id ends at the first '=' (size/crop params). Request a
        // 400x400 smart square crop: `-c-` = center/face-aware crop, `-l90`
        // = JPEG quality, `-rj` = raw JSON-friendly bytes. (The `-p-` smart
        // person framing variant is tried by nothing else here; `-c-` is
        // the reliable face-centered crop for group photos.)
        let base = url.split('=').next().unwrap_or(url);
        Some(format!("{base}=w400-h400-c-l90-rj"))
    } else {
        Some(url.to_owned())
    }
}

/// Fetch an album's tracklist directly from YouTube Music InnerTube
/// `/browse` using the album's `browseId` (`MPREb...`). Returns numbered
/// playable rows in album order (no yt-dlp process at all). The album
/// title from the browse header backs the channel field so rows read
/// "<Artist>" consistently.
pub fn innertube_album_tracks(
    browse_id: &str,
    fallback_artist: &str,
    fallback_cover: Option<String>,
) -> Result<Vec<OnlineTrack>, String> {
    const ENDPOINT: &str = "https://music.youtube.com/youtubei/v1/browse?prettyPrint=false";
    let body = serde_json::json!({
        "context": innertube_client_context(),
        "browseId": browse_id,
    });
    let value = innertube_post(ENDPOINT, body)?;
    // Album artist: the page header's title run ("Album - <Name>" or the
    // dedicated album page's runs), with the byline for the artist name —
    // falling back to the artist profile name the caller already knows
    // (some album page layouts omit the parseable subtitle).
    let album_artist = value
        .pointer("/header/musicDetailHeaderRenderer/subtitle/runs")
        .or_else(|| {
            // THIRD layout (e.g. Backstreet Boys "Millennium", Ed Sheeran
            // "x"): no top-level /header at all — the
            // musicResponsiveHeaderRenderer lives inside the two-column
            // tabs' first sectionListRenderer. Prefer straplineTextOne
            // (the REAL artist); subtitle there is "Album • 2014" whose
            // first run is the release TYPE, never an artist.
            value
                .pointer(
                    "/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicResponsiveHeaderRenderer/straplineTextOne/runs",
                )
                .filter(|v| !v.as_array().unwrap_or(&vec![]).is_empty())
                .or_else(|| {
                    value.pointer(
                        "/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicResponsiveHeaderRenderer/subtitle/runs",
                    )
                })
                .filter(|v| !v.as_array().unwrap_or(&vec![]).is_empty())
        })
        .and_then(|v| v.as_array())
        .and_then(|runs| {
            runs.iter()
                .filter_map(|r| r.get("text").and_then(|t| t.as_str()))
                // Reject release-type words and bare years: YouTube Music
                // album headers put "Album" / "Single" / "EP" in subtitle
                // runs[0]. The FIRST NON-TYPE run is the artist.
                .find(|text| {
                    let t = text.trim();
                    let low = t.to_lowercase();
                    !matches!(
                        low.as_str(),
                        "album" | "single" | "ep" | "song" | "video" | "playlist"
                    ) && !(t.len() == 4 && t.chars().all(|c| c.is_ascii_digit()))
                        && !t.is_empty()
                })
                .map(clean_topic_artist)
        })
        .filter(|a| !a.is_empty())
        .unwrap_or_else(|| fallback_artist.to_owned());
    // Canonical ALBUM COVER + ALBUM TITLE: some album pages carry a full
    // musicDetailHeaderRenderer; others (e.g. "Millennium 2.0") have an
    // EMPTY /header and put the title + cover in
    // /microformatDataRenderer.{title,thumbnail.thumbnails}. Try the
    // header first, then microformat — without this the album title came
    // back empty (killing the ATV resolution pass) and the cover None
    // (leaving hqdefault video frames on every row).
    // THIRD layout probe: header inside the two-column tabs' first
    // sectionListRenderer (Backstreet Boys "Millennium", Ed Sheeran "x").
    const TABS_HEADER_BASE: &str = "/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicResponsiveHeaderRenderer";
    let mut album_cover = value
        .pointer("/header/musicDetailHeaderRenderer/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
        .or_else(|| {
            value.pointer("/header/musicResponsiveHeaderRenderer/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
        })
        .or_else(|| {
            value.pointer(&format!(
                "{TABS_HEADER_BASE}/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails"
            ))
        })
        .and_then(|v| v.as_array())
        .and_then(|list| list.last())
        .and_then(|t| t.get("url"))
        .and_then(|u| u.as_str())
        .map(str::to_owned);
    let mut album_title = value
        .pointer("/header/musicDetailHeaderRenderer/title/runs/0/text")
        .or_else(|| value.pointer("/header/musicResponsiveHeaderRenderer/title/runs/0/text"))
        .or_else(|| value.pointer(&format!("{TABS_HEADER_BASE}/title/runs/0/text")))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    if album_cover.is_none() {
        album_cover = fallback_cover.clone();
    }
    if album_cover.is_none() || album_title.is_empty() {
        // Microformat fallback (present on EVERY album page).
        if album_cover.is_none() {
            album_cover = value
                .pointer("/microformatDataRenderer/thumbnail/thumbnails")
                .and_then(|v| v.as_array())
                .and_then(|list| list.last())
                .and_then(|t| t.get("url"))
                .and_then(|u| u.as_str())
                .map(str::to_owned);
        }
        if album_title.is_empty() {
            album_title = value
                .pointer("/microformatDataRenderer/title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
        }
        let _ = &album_title;
    }
    let mut out: Vec<OnlineTrack> = Vec::new();
    // Album tracklists live in one of TWO container shapes depending on the
    // page layout: singleColumn tabs (classic) or twoColumn secondary
    // contents. Walk BOTH, collecting every musicShelfRenderer's rows.
    let mut rows: Vec<serde_json::Value> = Vec::new();
    for root in [
        "/contents/singleColumnBrowseResultsRenderer/tabs",
        "/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer/contents",
        "/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents",
        "/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer/contents",
    ] {
        if let Some(nodes) = value.pointer(root).and_then(|v| v.as_array()) {
            for node in nodes {
                // Tabs carry a nested tabRenderer; section lists carry the
                // shelf directly.
                let sections: Vec<&serde_json::Value> = if root.contains("/tabs") && root.ends_with("/tabs") {
                    node.get("tabRenderer")
                        .and_then(|t| t.pointer("/content/sectionListRenderer/contents"))
                        .and_then(|v| v.as_array())
                        .map(|a| a.iter().collect())
                        .unwrap_or_default()
                } else {
                    vec![node]
                };
                for section in sections {
                    if let Some(contents) = section
                        .pointer("/musicShelfRenderer/contents")
                        .and_then(|v| v.as_array())
                    {
                        rows.extend(contents.clone());
                    }
                }
            }
        }
        if !rows.is_empty() {
            break;
        }
    }
    for row in &rows {
        let Some(r) = row.get("musicResponsiveListItemRenderer") else {
            continue;
        };
        let Some(mut track) = parse_row_into_track(r) else {
            continue;
        };
        // YouTube Music album pages occasionally surface non-audio rows
        // (videos attached to the album). Studio audio only: reject both
        // blocklisted markers AND any explicit "(... Video)" / "Video)"
        // title suffix, since an album track must never be a music video.
        let tl = track.title.to_lowercase();
        if is_non_song_title(&track.title)
            || tl.contains("video)")
            || tl.ends_with(" video")
            || tl.contains("music video")
            || tl.contains("pink heart video")
        {
            continue;
        }
        // Album rows index with an index column; titles may carry the
        // artist prefix. ALWAYS stamp the album artist (rows on YTM album
        // pages commonly omit the artist column entirely) — a saved track
        // from an album must never carry a blank artist.
        track.channel = album_artist.clone();
        track.raw_channel = album_artist.clone();
        // EVERY row renders the album's own cover art (shared artwork) —
        // never a per-video thumbnail (which for album rows is often the
        // music video's frame). Rows without an album cover keep None
        // (monogram fallback) until the ATV pass assigns a square cover.
        track.thumbnail_url = album_cover.clone();
        out.push(track);
    }

    // ===== ATV studio-audio resolution =====
    // MOVED to `resolve_album_atv_twins` (called in the background by the
    // app AFTER the browse rows render — the album click shows the
    // tracklist immediately; the ATV swaps then update each row's video_id
    // in place). `innertube_album_tracks` returns browse rows only.
    Ok(out)
}

/// Resolve every album row's OMV (Official Music Video) id to its ATV
/// (studio audio) twin via YouTube Music Songs-filter searches, updating
/// the tracks IN PLACE. Same exact matcher as before (exact + bilingual
/// left-half title match, artist-verified channel gate, closest-duration
/// tiebreak, per-row fallback search, ATV-authoritative duration) — only
/// the scheduling changed: the app calls this on a background thread so
/// the tracklist renders without waiting for 2..N sequential search
/// round-trips.
/// Safety rule: the app must resolve a row's ATV twin right before
/// playback if the user clicks before this finishes (see
/// `resolve_one_track_atv`).
pub fn resolve_album_atv_twins(
    tracks: &mut [OnlineTrack],
    album_title: &str,
    album_artist: &str,
    fallback_artist: &str,
    fallback_cover: Option<String>,
) {
    let album_cover = fallback_cover;
    if tracks.is_empty() {
        return;
    }
    // A title-less album skips the pass only when it is a real album-size
    // list (the per-row fallback below would fire N searches). A 1-row
    // slice (the resolve_one_track_atv click-safety path) always runs —
    // its per-row query is the row's own "<artist> <title>" search.
    if album_title.is_empty() && tracks.len() > 2 {
        return;
    }
    let out = &mut *tracks;
    let artist_for_query = if !album_artist.is_empty() {
        album_artist.to_owned()
    } else {
        fallback_artist.to_owned()
    };
        // Query 1: "<artist> <album title>" (the album's own name).
        // Query 2 (supplementary): "<artist> <first token of the title>" —
        // albums with edition suffixes ("x (Deluxe Edition)") return
        // incomplete Songs shelves for the full title, while the bare
        // title token covers more of the tracklist (measured for Ed
        // Sheeran's "x": 3/16 vs 7/16 rows matched; "Photograph" only
        // appears under the short query). Both result sets are merged;
        // the duration-closest candidate still wins per row.
        let short_title = album_title
            .split_whitespace()
            .next()
            .unwrap_or(&album_title)
            .to_owned();
        let queries = [
            format!("{artist_for_query} {album_title}"),
            if short_title.eq_ignore_ascii_case(&album_title) {
                String::new()
            } else {
                format!("{artist_for_query} {short_title}")
            },
        ];
        let artist_norm = normalize_artist_match(&album_artist);
        let mut atv: Vec<(String, String, Option<String>, u32, String)> = Vec::new();
        let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        // Parse one Songs-search response into gate-verified ATV entries.
        // Shared by the two album-level queries and the per-row fallback.
        let collect_atv_rows = |search_value: &serde_json::Value,
                                atv: &mut Vec<(String, String, Option<String>, u32, String)>,
                                seen_ids: &mut std::collections::HashSet<String>| {
            let mut atv_rows: Vec<serde_json::Value> = Vec::new();
            if let Some(sections) = search_value
                .pointer("/contents/tabbedSearchResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents")
                .and_then(|v| v.as_array())
            {
                for section in sections {
                    if let Some(rows) = section
                        .pointer("/musicShelfRenderer/contents")
                        .and_then(|v| v.as_array())
                    {
                        atv_rows.extend(rows.clone());
                    }
                }
            }
            for row in &atv_rows {
                let Some(r) = row.get("musicResponsiveListItemRenderer") else {
                    continue;
                };
                // ATV rows only: the search shelf marks the type on the
                // play endpoint config.
                let mvtype = r
                    .pointer("/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/watchEndpointMusicSupportedConfigs/watchEndpointMusicConfig/musicVideoType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if mvtype != "MUSIC_VIDEO_TYPE_ATV" {
                    continue;
                }
                let Some(t) = parse_row_into_track(r) else {
                    continue;
                };
                // Strict studio-audio verification: channel must match the
                // album artist (Topic channels carry " - Topic", stripped).
                let channel_ok = artist_norm.is_empty()
                    || normalize_artist_match(&clean_topic_artist(&t.channel)) == artist_norm
                    || normalize_artist_match(&clean_topic_artist(&t.channel))
                        .contains(&artist_norm);
                if !channel_ok {
                    continue;
                }
                if !seen_ids.insert(t.id.clone()) {
                    continue;
                }
                let thumb = t
                    .thumbnail_url
                    .clone()
                    .unwrap_or_default();
                atv.push((
                    t.title.to_lowercase(),
                    t.id.clone(),
                    Some(thumb),
                    t.duration_secs,
                    t.channel.clone(),
                ));
            }
        };
        for album_query in queries.iter().filter(|q| !q.is_empty()) {
            let search_body = serde_json::json!({
                "context": innertube_client_context(),
                "query": album_query,
                "params": "EgWKAQIIAWoKEAMQBBAJEAoQBQ%3D%3D",
            });
            let Ok(search_value) = innertube_post(
                "https://music.youtube.com/youtubei/v1/search?prettyPrint=false",
                search_body,
            ) else {
                continue;
            };
            collect_atv_rows(&search_value, &mut atv, &mut seen_ids);
        }
        // Per-row fallback: rows the album-level queries missed (Ed
        // Sheeran's "Photograph" on "x (Deluxe Edition)" — the full-title
        // Songs shelf is incomplete and the short-title query can come
        // back without it) get ONE dedicated "<artist> <row title>" Songs
        // search so a bilingual/unique row never keeps its OMV id.
        for row in out.iter() {
            if atv.iter().any(|(t, _, _, _, _)| {
                *t == row.title.to_lowercase()
                    || *t == row
                        .title
                        .split(" - ")
                        .next()
                        .unwrap_or(&row.title)
                        .trim()
                        .to_lowercase()
            }) {
                continue;
            }
            let row_query = format!("{artist_for_query} {}", row.title);
            let search_body = serde_json::json!({
                "context": innertube_client_context(),
                "query": row_query,
                "params": "EgWKAQIIAWoKEAMQBBAJEAoQBQ%3D%3D",
            });
            let Ok(search_value) = innertube_post(
                "https://music.youtube.com/youtubei/v1/search?prettyPrint=false",
                search_body,
            ) else {
                continue;
            };
            collect_atv_rows(&search_value, &mut atv, &mut seen_ids);
        }
        // Resolve each OMV row to its ATV twin.
        for row in out.iter_mut() {
            // Bilingual album rows ("美麗之最 - The Most Beautiful") never
            // equal the ATV search result's plain title ("美麗之最") — exact
            // matching silently failed and the row kept its OMV video id
            // (playing the Official MV with raw uploader metadata). Match
            // against BOTH the full title and the part before the first
            // " - " (the CJK song-name half).
            let norm_full = row.title.to_lowercase();
            let norm_left = row
                .title
                .split(" - ")
                .next()
                .unwrap_or(&row.title)
                .trim()
                .to_lowercase();
            let dur = row.duration_secs;
            let candidates: Vec<&(String, String, Option<String>, u32, String)> = atv
                .iter()
                .filter(|(t, _, _, _, _)| *t == norm_full || *t == norm_left)
                .collect();
            if candidates.is_empty() {
                // Unmatched row: keep the browse-provided album cover when
                // the row already has one; only fill from the album cover
                // fallback otherwise (never an hqdefault video frame).
                if row.thumbnail_url.is_none() {
                    row.thumbnail_url = album_cover.clone();
                }
                continue;
            }
            // Closest duration wins when multiple ATV entries share the
            // title (radios/remixes filtered above by the ATV gate).
            let best = if dur > 0 {
                candidates
                    .iter()
                    .min_by_key(|(_, _, _, d, _)| {
                        (i64::from(*d) - i64::from(dur)).abs()
                    })
                    .copied()
            } else {
                candidates.first().copied()
            };
            if let Some((_, id, thumb, atv_dur, _ch)) = best {
                row.id = id.clone();
                // ATV rows carry a clean square googleusercontent cover;
                // use it (falls back to the album cover when absent).
                row.thumbnail_url = Some(
                    thumb
                        .clone()
                        .unwrap_or_else(|| {
                            album_cover
                                .clone()
                                .unwrap_or_else(|| {
                                    format!(
                                        "https://i.ytimg.com/vi/{id}/hqdefault.jpg",
                                    )
                                })
                        }),
                );
                if *atv_dur > 0 {
                    // The row now PLAYS the ATV id, so the ATV's own duration
                    // is the authoritative one. Previously it was adopted
                    // only when the shelf row had none — a shelf row carrying
                    // the OMV's duration (e.g. 3:55) kept it while the audio
                    // actually ran 3:58, so the row/seek-bar total ended
                    // before the song did.
                    row.duration_secs = *atv_dur;
                }
            }
        }
}

/// Resolve ONE track's ATV twin right before playback (the app's safety
/// rule when the user clicks before the background album-wide ATV pass
/// finishes): one Songs-filter search for "<artist> <row title>", pick the
/// artist-verified ATV candidate closest to the row's duration. Returns
/// Some((video_id, duration)) when an ATV twin was found; the OMV id must
/// then never be played. Cheap (one HTTPS POST, no yt-dlp).
/// Resolve ONE track's ATV twin right before playback (the app's click-
/// safety rule): runs the EXACT full album ATV matcher (dual album query
/// skipped, bilingual left-half match, MUSIC_VIDEO_TYPE_ATV gate, artist
/// channel verification, closest duration, ATV-authoritative duration)
/// on a one-row slice — one or two HTTPS POSTs, no yt-dlp. Returns
/// Some((video_id, duration)) when an ATV twin was found; the OMV id must
/// then never be played.
pub fn resolve_one_track_atv(
    row_title: &str,
    row_duration: u32,
    artist: &str,
) -> Option<(String, u32)> {
    let mut row = OnlineTrack {
        id: String::new(),
        title: row_title.to_owned(),
        channel: artist.to_owned(),
        raw_channel: artist.to_owned(),
        duration_secs: row_duration,
        thumbnail_url: None,
    };
    resolve_album_atv_twins(
        std::slice::from_mut(&mut row),
        "",
        artist,
        artist,
        None,
    );
    // Unresolved (id still the empty placeholder): no ATV twin found.
    if row.id.is_empty() {
        return None;
    }
    Some((row.id, row.duration_secs))
}

/// Staged artist profile fetch: identical to `fetch_artist_profile`, but
/// when `on_header` is Some it is invoked the moment the channel browse
/// (step 3) completes — carrying banner URL, avatar, subscriber count, and
/// the ~5-row Popular preview — BEFORE the sequential full-songs
/// continuation (step 4) starts. The UI renders the hero immediately and
/// downloads banner/avatar images in parallel with stage 2. The returned
/// `ArtistProfileData` is always the COMPLETE profile (never persist a
/// preview-only entry as finished).
pub fn fetch_artist_profile_staged(
    cmd: &CommandTemplate,
    artist_name: &str,
    mut on_header: Option<&mut dyn FnMut(ArtistProfileData)>,
) -> ArtistProfileData {
    let artist = clean_topic_artist(artist_name);
    // Take the callback out of the Option by value so it can move into the
    // browse call (avoids reborrow lifetime issues with early returns).
    let on_header = on_header.take();
    // PRIMARY: InnerTube artist browse (HTTPS, no yt-dlp) — avatar, banner,
    // subscriber count, official Songs shelf (zero MVs / fan uploads) and
    // Albums / Singles & EPs shelves in two fast POSTs.
    if let Ok((browse_id, search_avatar)) = innertube_artist_browse_id(&artist) {
        if let Ok(mut data) =
            innertube_artist_browse(&browse_id, &artist, search_avatar.clone(), on_header)
        {
            if data.avatar_url.is_none() {
                data.avatar_url = search_avatar;
            }
            if !data.top_tracks.is_empty() {
                return data;
            }
        }
    }
    // FALLBACK: the legacy yt-dlp / search-page pipeline (silent — the
    // InnerTube attempt simply failed).
    let mut data = ArtistProfileData {
        artist: artist.clone(),
        ..Default::default()
    };
    let query = format!("{artist} topic");
    if let Ok(value) = innertube_artist_search(&query) {
        // Trust gate: the header card is only the artist's OWN when its
        // title / the top-hit channel matches the normalized artist name
        // (ignoring "/", "-", spaces and " - Topic"). Otherwise the whole
        // header (avatar/banner) is from a different artist and must be
        // discarded — this is how "HUNTR/X" picked up a random user photo.
        let artist_norm = normalize_artist_match(&artist);
        let header_artist = value
            .pointer("/header/musicImmersiveHeaderRenderer/title/runs/0/text")
            .or_else(|| value.pointer("/header/musicVisualHeaderRenderer/title/runs/0/text"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let header_norm = normalize_artist_match(&clean_topic_artist(header_artist));
        let header_matches = !header_norm.is_empty()
            && (header_norm == artist_norm
                || artist_norm.contains(&header_norm)
                || header_norm.contains(&artist_norm));
        // The Immersive header is YT Music's dedicated artist page — when
        // its title matches, avatar/banner are trustworthy.
        if header_matches {
            data.avatar_url = value
                .pointer("/header/musicImmersiveHeaderRenderer/thumbnail/contentThumbnailRenderer/image")
                .and_then(largest_thumbnail)
                .or_else(|| {
                    value
                        .pointer("/header/musicVisualHeaderRenderer")
                        .and_then(largest_thumbnail)
                });
            data.banner_url = value
                .pointer("/header/musicVisualHeaderRenderer/banner/contentThumbnailRenderer/image")
                .or_else(|| value.pointer("/header/musicVisualHeaderRenderer"))
                .and_then(largest_thumbnail);
        }
        // Non-matching headers still contribute nothing to the avatar.
        let _ = &data.banner_url;
        let subs_direct = if header_matches {
            value
                .pointer("/header/musicImmersiveHeaderRenderer/subscriptionButton/subscribeButtonRenderer/subscriberCountText/simpleText")
                .and_then(|v| v.as_str().map(str::to_owned))
        } else {
            None
        };
        if let Some(subs) = subs_direct
            .or_else(|| {
                // Generic sweep: any subscriberCountText on the page.
                fn sweep(node: &serde_json::Value) -> Option<String> {
                    if let Some(text) = node.get("subscriberCountText").and_then(|s| {
                        s.get("simpleText")
                            .and_then(|t| t.as_str())
                            .or_else(|| s.pointer("/runs/0/text").and_then(|t| t.as_str()))
                    }) {
                        return Some(text.to_owned());
                    }
                    if let Some(map) = node.as_object() {
                        for v in map.values() {
                            if let Some(found) = sweep(v) {
                                return Some(found);
                            }
                        }
                    }
                    if let Some(list) = node.as_array() {
                        for v in list {
                            if let Some(found) = sweep(v) {
                                return Some(found);
                            }
                        }
                    }
                    None
                }
                sweep(&value)
            })
        {
            data.subscribers = parse_subscriber_label(&subs);
        }
        // Track rows from every musicShelf on the page.
        let mut seen = std::collections::HashSet::new();
        if let Ok((tracks, _)) = parse_innertube_songs_public(&value) {
            for track in tracks {
                if seen.insert(track.id.clone()) {
                    data.top_tracks.push(ArtistTrack {
                        track,
                        views: String::new(),
                        album: None,
                    });
                }
            }
        }
    }
    // 2) yt-dlp search for view counts + album fields; merged by video id
    //    so InnerTube rows keep their clean artist/duration while gaining
    //    the richer metadata.
    let mut merged = std::collections::HashMap::new();
    let flat = format!("ytsearch15:{query}");
    if let Ok(text) = run_flat_search(
        cmd,
        &[
            "--flat-playlist",
            "--print",
            "%(id)s\t%(title)s\t%(channel,uploader|Unknown Artist)s\t%(duration)s\t%(view_count)s\t%(album)s",
            &flat,
        ],
    ) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line == "NA" {
                continue;
            }
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 4 {
                continue;
            }
            let id = parts[0].trim().to_owned();
            if id.len() != 11 {
                continue;
            }
            let title = parts[1].trim().to_owned();
            let raw_channel = parts[2].trim().to_owned();
            let channel = clean_topic_artist(&raw_channel);
            let duration_secs = extract_duration(&serde_json::json!({
                "duration": serde_json::Value::Null,
                "duration_string": parts[3].trim().to_owned(),
            }));
            let views = parts
                .get(4)
                .and_then(|v| v.trim().replace(',', "").parse::<u64>().ok())
                .filter(|n| *n > 0)
                .map(format_compact_views)
                .unwrap_or_default();
            let album = parts
                .get(5)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty() && s != "NA");
            merged.insert(
                id.clone(),
                ArtistTrack {
                    track: OnlineTrack {
                        id,
                        title,
                        channel: channel.clone(),
                        raw_channel,
                        duration_secs,
                        thumbnail_url: None,
                    },
                    views,
                    album: album.clone(),
                },
            );
            if let Some(a) = &album {
                if !data.albums.contains(a) {
                    data.albums.push(a.clone());
                }
            }
        }
    }
    // Merge: enrich InnerTube rows with yt-dlp views/album, then append
    // yt-dlp-only rows, deduped by id. Sort by views presence descending so
    // the most-popular rows lead the Popular tab.
    for row in data.top_tracks.iter_mut() {
        if let Some(m) = merged.remove(&row.track.id) {
            if row.views.is_empty() {
                row.views = m.views.clone();
            }
            if row.album.is_none() {
                row.album = m.album.clone();
            }
            if row.track.thumbnail_url.is_none() {
                row.track.thumbnail_url = m.track.thumbnail_url.clone();
            }
        }
    }
    let mut extras: Vec<ArtistTrack> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for row in &data.top_tracks {
        seen.insert(row.track.id.clone());
    }
    for m in merged.into_values() {
        if seen.insert(m.track.id.clone()) {
            extras.push(m);
        }
    }
    // Non-song uploads (lyric videos, dance covers, reactions, karaokes...)
    // never belong on an artist's Popular list.
    data.top_tracks.retain(|r| !is_non_song_title(&r.track.title));
    extras.retain(|r| !is_non_song_title(&r.track.title));
    data.top_tracks.append(&mut extras);
    data.top_tracks.sort_by_key(|r| std::cmp::Reverse(!r.views.is_empty()));


    // 4) REAL channel avatar + banner: yt-dlp channel lookup. The
    //    `--playlist-items 0` flag stops the walk before any tab contents,
    //    so only the channel header JSON (thumbnails, follower count) is
    //    fetched. Two candidate channels are tried (the @handle form and a
    //    quoted "<artist> official artist" channel search), and a
    //    candidate is ONLY accepted when its channel name closely matches
    //    the requested artist — names like "HUNTR/X" otherwise resolve to
    //    random unrelated accounts via the slash-stripped handle.
    let normalized_artist = normalize_artist_match(&artist);
    let candidates: Vec<String> = {
        let mut c = Vec::new();
        // 1. @handle form (slash/spaces stripped) — matched only after the
        //    name check below passes.
        let handle = artist
            .chars()
            .filter(|ch| ch.is_alphanumeric() || matches!(*ch, ' ' | '-' | '_'))
            .collect::<String>()
            .replace(' ', "");
        if !handle.is_empty() {
            c.push(format!("https://www.youtube.com/@{handle}"));
        }
        // 2. Exact-quoted channel search for the official artist / Topic
        //    channel (yt-dlp channel search returns channel pages for
        //    CHANNEL-type results).
        c.push(format!(
            "ytsearch2:\"{}\" official artist channel",
            artist.replace('"', "")
        ));
        c
    };
    for url in &candidates {
        // Channel-search results can include videos; the header JSON is
        // only meaningful when the extractor resolved a channel page.
        let Ok(text) = run_flat_search_timeout(
            cmd,
            &[
                "--playlist-items",
                "0",
                "--dump-single-json",
                "--no-warnings",
                url,
            ],
            10,
        ) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text.trim()) else {
            continue;
        };
        // Identity check: channel / uploader / title must closely match the
        // artist. A random unrelated account ("Troy Douglas HuntrX") fails
        // the full-token containment, while "HUNTR/X", "Backstreet Boys -
        // Topic", "Charlie Puth Official" pass.
        let channel_name = value
            .get("channel")
            .or_else(|| value.get("uploader"))
            .or_else(|| value.get("title"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let channel_norm = normalize_artist_match(&clean_topic_artist(channel_name));
        let name_matches = !channel_norm.is_empty()
            && (channel_norm == normalized_artist
                || channel_norm.starts_with(&format!("{normalized_artist} "))
                || normalized_artist.starts_with(&format!("{channel_norm} "))
                || channel_norm.contains(&normalized_artist));
        if !name_matches {
            continue;
        }
        let thumbs = value
            .get("thumbnails")
            .and_then(|t| t.as_array())
            .cloned()
            .unwrap_or_default();
        // Square thumb = the real channel avatar (yt3... host).
        let best_avatar = thumbs
            .iter()
            .filter_map(|t| {
                let url = t.get("url")?.as_str()?;
                let w = t.get("width").and_then(|w| w.as_u64());
                let h = t.get("height").and_then(|h| h.as_u64());
                // Skip banner-crop variants (fcrop64 param) and
                // non-square thumbs.
                if url.contains("fcrop64") {
                    return None;
                }
                match (w, h) {
                    (Some(w), Some(h)) if w == h => Some((w, url.to_owned())),
                    (None, _) => Some((0, url.to_owned())),
                    _ => None,
                }
            })
            .max_by_key(|(w, _)| *w);
        if let Some((_, url)) = best_avatar {
            data.avatar_url = Some(url);
        }
        // Widest thumb = channel banner.
        if data.banner_url.is_none() {
            if let Some(best) = thumbs
                .iter()
                .filter_map(|t| {
                    let url = t.get("url")?.as_str()?;
                    let w = t.get("width").and_then(|w| w.as_u64()).unwrap_or(0);
                    Some((w, url.to_owned()))
                })
                .max_by_key(|(w, _)| *w)
            {
                let (_, url) = best;
                data.banner_url = Some(url);
            }
        }
        // Real subscriber count straight from the channel header.
        if data.subscribers.is_empty() {
            if let Some(n) = value.get("channel_follower_count").and_then(|c| c.as_u64()) {
                let compact = format_compact_count(n);
                data.subscribers = format!("{compact} subscribers");
            }
        }
        break; // trusted channel found: stop trying candidates
    }
    // Last-resort avatar: keep whatever InnerTube header gave us. When no
    // trustworthy channel matched, fall back to the HIGHEST-PRIORITY
    // matched official song's own thumbnail (its channel was already
    // verified to be the artist's Topic/official channel by the sort in
    // the search pipeline) — never a random channel's avatar.
    if data.avatar_url.is_none() {
        let official = data
            .top_tracks
            .iter()
            .find(|r| {
                r.track.raw_channel.to_lowercase().ends_with(" - topic")
                    || clean_topic_artist(&r.track.raw_channel)
                        .eq_ignore_ascii_case(&artist)
            })
            .or_else(|| data.top_tracks.first());
        if let Some(row) = official {
            data.avatar_url = Some(format!(
                "https://i.ytimg.com/vi/{}/hqdefault.jpg",
                row.track.id
            ));
        }
    }
    data
}

/// Normalized form for channel/artist name matching: lowercase, all
/// non-alphanumerics dropped ("HUNTR/X" -> "huntrx"). Pure containment on
/// this form decides whether a channel belongs to the artist.
fn normalize_artist_match(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .collect::<String>()
        .to_lowercase()
}

// ---------------------------------------------------------------------------
// Persistent artist-profile cache: %APPDATA%\Sonorartist_cache.json —
// revisiting an artist opens instantaneously with zero yt-dlp / CPU spike.
// Entries hold the full profile (avatar, banner, subscribers, Popular
// tracks AND fetched albums) plus the fetch timestamp.
// ---------------------------------------------------------------------------

/// One on-disk cache entry: profile + when it was fetched.
#[derive(Serialize, Deserialize, Clone)]
pub struct CachedArtistProfile {
    pub data: ArtistProfileData,
    /// True once the (slow) Albums fetch has also completed and been
    /// folded into `data.album_releases`.
    pub albums_loaded: bool,
    /// Unix seconds of the fetch; entries older than ARTIST_CACHE_TTL_SECS
    /// are re-fetched on access.
    pub fetched_at: u64,
    /// Fetched album tracklists keyed by album browseId (`MPREb...`) so
    /// reopening any album's detail view is instant (no network at all).
    #[serde(default)]
    pub album_tracks: std::collections::HashMap<String, Vec<OnlineTrack>>,
    /// Per-album ATV resolution flag: true only when the tracklist's rows
    /// have been through the ATV studio-audio swap (OMV -> ATV). A cached
    /// tracklist without this flag holds RAW browse rows (possibly OMV
    /// ids) and must be re-resolved before any playback/commit; opening
    /// the album still renders the raw rows immediately for browsing.
    #[serde(default)]
    pub atv_resolved:
        std::collections::HashMap<String, bool>,
}

/// Cache lifetime: 7 days. Artist discographies move slowly; a week-old
/// Popular list is still fresh for a music app.
pub const ARTIST_CACHE_TTL_SECS: u64 = 7 * 24 * 60 * 60;

/// Cache schema version. Bumped when the fetch pipeline changes in a way
/// that makes old cached entries wrong (e.g. the unguarded avatar lookup
/// that matched "HUNTR/X" to a random user photo): older files are
/// discarded wholesale on load. v14: album tracklists cached by the old
/// ATV matcher hold OMV (Official Music Video) ids for rows the album
/// queries missed ("Photograph" on "x (Deluxe Edition)" played the 4:34
/// MV instead of the 4:19 studio audio) — re-fetch with the per-row
/// fallback resolver.
/// v15: the background-ATV speed pass made some cache writers store raw
/// browse rows (hover prefetch) — entries now carry per-album
/// `atv_resolved` flags; anything without the flag is treated as
/// unresolved and re-resolved on open.
pub const ARTIST_CACHE_VERSION: u32 = 15;

/// Cache file path: same data-dir convention as persist.rs
/// (%APPDATA%\Sonorartist_cache.json or the portable fallback).
fn artist_cache_path() -> std::path::PathBuf {
    let dir = std::env::var("SONORA_DATA_DIR")
        .ok()
        .filter(|d| !d.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var("APPDATA")
                .ok()
                .filter(|a| !a.is_empty())
                .map(|a| std::path::PathBuf::from(a).join("Sonora"))
                .unwrap_or_else(|| std::path::PathBuf::from("."))
        });
    dir.join("artist_cache.json")
}

/// Load the whole artist cache from disk (None on any failure or on a
/// schema-version mismatch — stale entries from older fetch logic are
/// discarded rather than served).
pub fn load_artist_cache() -> Option<std::collections::HashMap<String, CachedArtistProfile>> {
    let path = artist_cache_path();
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    // Accept both the versioned envelope and the bare map (older builds).
    if let Some(v) = value.get("version").and_then(|v| v.as_u64()) {
        if v != ARTIST_CACHE_VERSION as u64 {
            eprintln!("artist cache: stale schema v{v}, discarding");
            return None;
        }
    } else {
        // Bare map from an older build: untrusted avatars possible.
        return None;
    }
    serde_json::from_value(value.get("entries").cloned().unwrap_or(value)).ok()
}

/// Write the artist cache to disk (atomic-ish via .tmp rename; failures
/// logged, never fatal).
pub fn save_artist_cache(cache: &std::collections::HashMap<String, CachedArtistProfile>) {
    let path = artist_cache_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let envelope = serde_json::json!({
        "version": ARTIST_CACHE_VERSION,
        "entries": cache,
    });
    let Ok(json) = serde_json::to_string(&envelope) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    } else {
        eprintln!("artist cache: cannot write {}", tmp.display());
    }
}

/// Compact integer formatting ("12.4M", "947K") for subscriber counts.
fn format_compact_count(n: u64) -> String {
    let (value, suffix) = if n >= 1_000_000_000 {
        (n as f64 / 1_000_000_000.0, "B")
    } else if n >= 1_000_000 {
        (n as f64 / 1_000_000.0, "M")
    } else if n >= 1_000 {
        (n as f64 / 1_000.0, "K")
    } else {
        (n as f64, "")
    };
    if value >= 100.0 || suffix.is_empty() {
        format!("{value:.0}{suffix}")
    } else {
        format!("{value:.1}{suffix}")
    }
}

/// Thin wrapper so the artist fetcher can reuse the Songs-shelf parser
/// without exposing internals: returns (tracks, continuation).
fn parse_innertube_songs_public(
    value: &serde_json::Value,
) -> Result<SongSearchPage, String> {
    let (tracks, cont) = parse_innertube_songs(value);
    if tracks.is_empty() {
        Err("no tracks".to_owned())
    } else {
        Ok((tracks, cont))
    }
}

/// One InnerTube search POST used for the artist header + shelf. Same
/// WEB_REMIX context as `innertube_song_search`, but returns the raw JSON
/// so header (avatar/banner/subscribers) parsing stays local.
fn innertube_artist_search(query: &str) -> Result<serde_json::Value, String> {
    const ENDPOINT: &str = "https://music.youtube.com/youtubei/v1/search?prettyPrint=false";
    let body = serde_json::json!({
        "context": innertube_client_context(),
        "query": query,
    });
    innertube_post(ENDPOINT, body)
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
        let end = (1_048_576 + GOOGLEVIDEO_CHUNK - 1).min(total - 1);
        assert_eq!(end, GOOGLEVIDEO_CHUNK * 2 - 1);
        let last_end = (4 * GOOGLEVIDEO_CHUNK + GOOGLEVIDEO_CHUNK - 1).min(total - 1);
        assert_eq!(last_end, total - 1, "final chunk is clen-truncated");
    }

    #[test]
    fn googlevideo_detection() {
        assert!(is_googlevideo_url(
            "https://rr3---sn-abc.googlevideo.com/videoplayback?clen=1"
        ));
        assert!(!is_googlevideo_url("https://example.com/audio.m4a"));
        assert_eq!(GOOGLEVIDEO_CHUNK, 1_048_576);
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
            let resolved = resolve_stream_url(&cmd, video_id, None)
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
