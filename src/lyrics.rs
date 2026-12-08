//! Synced lyrics: LRC file discovery and `[mm:ss.xx]` timestamp parsing.
//! Sources: a sibling `.lrc` file next to the audio track, embedded
//! lyrics tags (parsed as LRC, per the `ItemKey::Lyrics` convention),
//! or an online fetch from LRCLIB when local sources come up empty.

use std::path::Path;
use std::time::Duration;

use lofty::file::TaggedFileExt;
use lofty::probe::read_from_path;
use lofty::tag::ItemKey;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct LyricLine {
    pub time: Duration,
    pub text: String,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub enum Lyrics {
    /// Real lyrics with timestamps, sorted by time.
    Synced(Vec<LyricLine>),
    /// Unsynced plain-text lyrics from an online source. Never persisted
    /// with timestamps; plain text is stable enough to cache.
    Plain(String),
    /// A background online fetch is in flight. Never persisted.
    #[serde(skip)]
    Searching,
    /// The online fetch failed; carries the reason for display. Never persisted.
    #[serde(skip)]
    Error(String),
    /// Track has no lyrics source at all.
    None,
}

/// Outcome of a background online lyrics fetch, including the failure
/// reason so the UI can show exactly what happened.
#[derive(Clone, Debug)]
pub enum LyricsFetch {
    Found(Vec<LyricLine>),
    /// Unsynced plain-text lyrics (no timestamps available).
    Plain(String),
    NotFound,
    Error(String),
}

/// Load synced lyrics for an audio file: sibling `.lrc` first, then
/// embedded `ItemKey::Lyrics` tags parsed as LRC.
pub fn load_for(path: &Path) -> Lyrics {
    if let Some(lrc_path) = lrc_sibling(path) {
        if let Ok(text) = std::fs::read_to_string(&lrc_path) {
            let lines = parse_lrc(&text);
            if !lines.is_empty() {
                return Lyrics::Synced(lines);
            }
        }
    }
    // Embedded lyrics tags (some formats store LRC text there).
    if let Ok(tagged) = read_from_path(path) {
        if let Some(tag) = tagged.primary_tag() {
            if let Some(text) = tag.get_string(ItemKey::Lyrics) {
                let lines = parse_lrc(text);
                if !lines.is_empty() {
                    return Lyrics::Synced(lines);
                }
            }
        }
    }
    Lyrics::None
}

// ---------------------------------------------------------------------------
// LRCLIB online lookup
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
#[allow(non_snake_case)]
struct LrcLibResponse {
    #[serde(default)]
    syncedLyrics: Option<String>,
}

#[derive(serde::Deserialize)]
#[allow(non_snake_case)]
struct LrcLibSearchItem {
    #[serde(default)]
    syncedLyrics: Option<String>,
    #[serde(default)]
    plainLyrics: Option<String>,
    /// Track duration in seconds, when the API provides it. LRCLIB emits
    /// this as a JSON float (`266.0`), so parse via f64.
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    trackName: Option<String>,
    #[serde(default)]
    artistName: Option<String>,
}

/// Keywords marking YouTube/web-download suffix junk in titles. Includes
/// Chinese tags common on YouTube (`歌词版`, `Cover`, `動態歌詞`).
const JUNK_KEYWORDS: [&str; 12] = [
    "official", "lyric", "video", "audio", "mv", "visualizer", "hd", "4k", "sub",
    "歌词", "歌詞", "cover",
];

/// Clean a track title for online search: strip smart/straight quotes, cut
/// everything after a `|` (YouTube metadata separator), and cut at the first
/// `(`, `[`, or `-` whose following text holds a junk keyword.
/// `"“Golden” Official Lyric Video | KPop Demon Hunters"` -> `"Golden"`.
pub fn clean_search_title(raw: &str) -> String {
    // 1. Strip surrounding/straight quotes anywhere.
    let mut cleaned: String = raw
        .chars()
        .filter(|&c| c != '"' && c != '“' && c != '”' && c != '\'' && c != '‘' && c != '’')
        .collect();
    // 2. `|` separates appended metadata in web-ripped titles: always cut.
    if let Some(pos) = cleaned.find('|') {
        cleaned.truncate(pos);
    }
    // 3. Remove bracketed junk tags wholesale (see `strip_junk_tags`).
    cleaned = strip_junk_tags(&cleaned);
    // 4. For '-' check every occurrence: only cut when the tail has a keyword.
    while let Some(pos) = cleaned.find('-') {
        let tail = &cleaned[pos + 1..];
        let tail_lower = tail.to_lowercase();
        if JUNK_KEYWORDS.iter().any(|k| tail_lower.contains(k)) {
            cleaned.truncate(pos);
        } else {
            break;
        }
    }
    // 5. Word-level cut: truncate at the first standalone junk word
    // ("Golden Official Lyric Video" -> "Golden").
    let words: Vec<&str> = cleaned.split_whitespace().collect();
    if let Some(cut) = words.iter().position(|w| {
        let wl = w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
        JUNK_KEYWORDS.contains(&wl.as_str())
    }) {
        if cut > 0 {
            cleaned = words[..cut].join(" ");
        }
    }
    cleaned.trim().to_owned()
}

/// Remove bracketed junk tags — `(Lyrics)`, `(Official Video)`,
/// `(Official HD Video)`, `(Audio)`, `[MV]`, `[4K]`, `(Sub Español)` —
/// from a title, repeatedly for both bracket styles. Meaningful
/// qualifiers like `(Remix)` or `(Live)` are kept: only tags whose
/// content matches a junk keyword (or is a language subtitle marker)
/// are cut.
fn strip_junk_tags(title: &str) -> String {
    let is_junk_tag = |inner: &str| -> bool {
        let lower = inner.to_lowercase();
        let words: Vec<String> = lower
            .split_whitespace()
            .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_owned())
            .collect();
        JUNK_KEYWORDS
            .iter()
            .any(|k| lower.contains(k) || words.iter().any(|w| w == *k))
            || lower.contains("sub")
            || lower.contains("español")
            || lower.contains("espanol")
    };
    // Char-index based scan: full-width brackets (`【`, `（`) are multi-byte,
    // so byte-offset slicing would panic on char boundaries.
    let chars: Vec<char> = title.chars().collect();
    let openers: [(char, char); 5] =
        [('(', ')'), ('[', ']'), ('（', '）'), ('【', '】'), ('［', '］')];
    let mut cleaned: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let Some((_, close)) = openers.iter().find(|(open, _)| *open == c) else {
            cleaned.push(c);
            i += 1;
            continue;
        };
        match chars[i + 1..].iter().position(|&ch| ch == *close) {
            // Balanced tag: drop it if junk, else keep it verbatim.
            Some(rel_end) => {
                let inner: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                if is_junk_tag(&inner) {
                    i += rel_end + 2;
                } else {
                    cleaned.extend(&chars[i..=i + rel_end + 1]);
                    i += rel_end + 2;
                }
            }
            // Unbalanced opener: junk-cut to the end if the tail is noise,
            // otherwise keep everything from here.
            None => {
                let tail: String = chars[i + 1..].iter().collect();
                if is_junk_tag(&tail) {
                    break;
                }
                cleaned.extend(&chars[i..]);
                break;
            }
        }
    }
    let cleaned: String = cleaned.into_iter().collect();
    // Collapse the double spaces removals leave behind, then trim.
    let mut result = cleaned;
    while result.contains("  ") {
        result = result.replace("  ", " ");
    }
    result.trim().to_owned()
}

/// Shared HTTP agent: NativeTls provider (Windows SChannel — avoids the
/// `ring` C dependency), 6-second global timeout, and the User-Agent header
/// LRCLIB's API guidelines require.
fn lrc_agent() -> ureq::Agent {    ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .timeout_global(Some(Duration::from_secs(6)))
        .user_agent("rustify-player/0.1.0")
        .build()
        .into()
}

fn parse_lrc_response(body: &str) -> Option<Vec<LyricLine>> {
    let lines = parse_lrc(body);
    (!lines.is_empty()).then_some(lines)
}

/// Collapse runs of whitespace into single spaces and trim.
fn normalize_query(text: &str) -> String {
    text.split_whitespace().collect::<Vec<&str>>().join(" ")
}

/// True when the artist is a meaningless placeholder that should be
/// omitted from searches.
fn is_placeholder_artist(artist: &str) -> bool {
    let a = artist.trim().to_lowercase();
    a.is_empty() || a == "unknown artist" || a == "unknown" || a == "various artists"
}

/// Noise words that mark pipe segments as junk rather than useful context.
const SEGMENT_NOISE: [&str; 8] = [
    "official", "lyric", "video", "audio", "mv", "visualizer", "sony", "animation",
];

/// Extract the best secondary search segment from the original title's
/// pipe-separated tail (e.g. `"KPop Demon Hunters"`), skipping noise
/// segments like "Official Lyric Video" or "Sony Animation".
fn secondary_segment(raw: &str) -> Option<String> {
    for segment in raw.split('|').skip(1) {
        let segment = clean_search_title(segment.trim());
        if segment.is_empty() {
            continue;
        }
        let lower = segment.to_lowercase();
        let noisy = SEGMENT_NOISE
            .iter()
            .any(|n| lower.contains(n));
        if !noisy {
            return Some(segment);
        }
    }
    None
}

/// Public wrapper so the app layer can clean YouTube titles when checking
/// whether a downloaded track already exists in the library.
pub fn clean_search_title_public(raw: &str) -> String {
    clean_search_title(raw)
}

/// Split a YouTube-style "Artist - Song" title on its first " - " (or a
/// bare hyphen between single spaces is not required; the longest half is
/// treated as the song). Returns (artist, song). Public wrapper for the
/// app layer's online-track lyrics lookup.
pub fn split_artist_song_public(title: &str) -> Option<(String, String)> {
    split_artist_song(title)
}

/// Split a YouTube-style "Artist - Song" title on its first " - " (or a
/// bare hyphen between single spaces is not required; the longest half is
/// treated as the song). Returns (artist, song).
fn split_artist_song(title: &str) -> Option<(String, String)> {
    // Prefer " - " (spaced dash) — the canonical YouTube separator.
    let spaced = title.find(" - ");
    let (pos, sep_len) = match spaced {
        Some(p) => (p, 3),
        None => (title.find('-')?, 1),
    };
    let left = title[..pos].trim();
    let right = title[pos + sep_len..].trim();
    if left.is_empty() || right.is_empty() {
        return None;
    }
    // Guard against cutting legit hyphenated words ("Half-Life Soundtrack")
    // — require both halves to look like multi-word phrases or the spaced
    // separator explicitly.
    if !title.contains(" - ") && !left.contains(' ') && !right.contains(' ') {
        return None;
    }
    Some((left.to_owned(), right.to_owned()))
}

/// Pick the best `/api/search` result: prefer entries whose trackName /
/// artistName EXACTLY match the requested title/artist (case-insensitive)
/// — this keeps the original-language version of a song and prevents an
/// English track from swapping to a translated/alternate-language entry —
/// then rank the remaining candidates by duration closeness. Entries with
/// synced lyrics always win over plain-text ones at the same tier.
/// Returns `None` when the list holds nothing usable.
fn pick_best_search_result(
    items: &[LrcLibSearchItem],
    track_duration: Duration,
    wanted_title: &str,
    wanted_artist: &str,
) -> Option<LyricsFetch> {
    let target = track_duration.as_secs_f64();
    let norm = |s: &str| -> String {
        s.trim().to_lowercase().chars().filter(|c| c.is_alphanumeric() || c.is_whitespace()).collect()
    };
    let want_title = norm(wanted_title);
    let want_artist = norm(wanted_artist);
    // 0 = exact artist+title, 1 = exact title only, 2 = everything else.
    let match_tier = |item: &LrcLibSearchItem| -> u8 {
        let title_ok = item
            .trackName
            .as_deref()
            .map(|t| norm(t) == want_title)
            .unwrap_or(false);
        if !title_ok {
            return 2;
        }
        let artist_ok = item
            .artistName
            .as_deref()
            .map(|a| norm(a) == want_artist)
            .unwrap_or(false);
        if artist_ok { 0 } else { 1 }
    };
    let rank = |item: &LrcLibSearchItem| -> (u8, u64) {
        (match_tier(item), {
            item.duration
                .map(|d| (d - target).abs().round() as u64)
                .unwrap_or(u64::MAX / 2)
        })
    };
    // 1. Closest-duration entry that has parseable synced lyrics
    //    (exact artist+title matches first, exact-title next).
    let mut synced: Vec<&LrcLibSearchItem> = items
        .iter()
        .filter(|i| i.syncedLyrics.as_deref().is_some_and(|t| !t.trim().is_empty()))
        .collect();
    synced.sort_by_key(|i| rank(i));
    for item in synced {
        if let Some(lines) = parse_lrc_response(item.syncedLyrics.as_deref().unwrap_or("")) {
            return Some(LyricsFetch::Found(lines));
        }
    }
    // 2. No synced version anywhere: best plain lyrics instead.
    let mut plain: Vec<&LrcLibSearchItem> = items
        .iter()
        .filter(|i| i.plainLyrics.as_deref().is_some_and(|t| !t.trim().is_empty()))
        .collect();
    plain.sort_by_key(|i| rank(i));
    if let Some(item) = plain.first() {
        let text = item.plainLyrics.as_deref().unwrap_or("").trim().to_owned();
        return Some(LyricsFetch::Plain(text));
    }
    None
}

/// True when an HTTP error string represents a rate-limit response (HTTP
/// 429) — terminal for the current fetch: automatic retries are never
/// issued for it, or the LRCLIB ban would only tighten.
pub fn is_rate_limit_error_pub(err: &str) -> bool {
    is_rate_limit_error(err)
}

/// True when an HTTP error string represents a rate-limit response (HTTP
/// 429) — terminal for the current fetch: automatic retries are never
/// issued for it, or the LRCLIB ban would only tighten.
fn is_rate_limit_error(err: &str) -> bool {
    err.contains("429") || err.to_lowercase().contains("too many requests")
}

/// Query `https://lrclib.net/api/get`; if that fails or returns no synced
/// lyrics, fall back to `/api/search` — first `q=<title> <secondary segment>`
/// (e.g. "Golden KPop Demon Hunters"), then `q=<title>`, then
/// `q=<title> <artist>` when the artist is a real name — picking the first
/// result with non-empty `syncedLyrics`. Runs on a background thread only.
/// Every exit path returns a `LyricsFetch` outcome with the failure reason
/// attached so the `Searching` state always resolves visibly.
pub fn fetch_online(
    title: &str,
    artist: &str,
    duration: Duration,
) -> LyricsFetch {
    let agent = lrc_agent();
    let cleaned_title = clean_search_title(title);
    let cleaned_artist = clean_search_title(artist);
    let mut last_error: Option<String> = None;

    // Candidate (title, artist) pairs, best first: the cleaned pair, then
    // the "Artist - Song" split embedded in the title (its song half with
    // the extracted artist, then song-only).
    let mut get_pairs: Vec<(String, String)> = Vec::new();
    if !is_placeholder_artist(&cleaned_artist) {
        get_pairs.push((cleaned_title.clone(), cleaned_artist.clone()));
    }
    if let Some((embedded_artist, song)) = split_artist_song(&cleaned_title) {
        if !is_placeholder_artist(&embedded_artist) {
            get_pairs.push((song.clone(), embedded_artist.clone()));
        }
    }
    for (track_name, artist_name) in &get_pairs {
        let get_url = "https://lrclib.net/api/get";
        let duration_secs = duration.as_secs().to_string();
        let get_result = agent
            .get(get_url)
            .query("track_name", track_name)
            .query("artist_name", artist_name)
            .query("duration", &duration_secs)
            .call();
        match get_result {
            Ok(mut response) => {
                match response.body_mut().read_json::<LrcLibResponse>() {
                    Ok(parsed) => {
                        if let Some(text) = parsed.syncedLyrics.as_deref() {
                            if let Some(lines) = parse_lrc_response(&text) {
                                return LyricsFetch::Found(lines);
                            }
                        }
                    }
                    Err(e) => last_error = Some(format!("Lyrics error: {e}")),
                }
            }
            Err(e) => {
                let err = format!("Lyrics error: {e}");
                if is_rate_limit_error(&err) {
                    return LyricsFetch::Error(err);
                }
                last_error = Some(err);
            }
        }
    }

    // 2. Search fallback: "<title> <secondary segment>" first (best match),
    // then the plain title, then "<title> <artist>" for real artists, then
    // the split "Artist - Song" form when the title embeds both.
    let search_url = "https://lrclib.net/api/search";
    let mut queries: Vec<String> = Vec::new();
    if let Some(segment) = secondary_segment(title) {
        queries.push(normalize_query(&format!("{cleaned_title} {segment}")));
    }
    queries.push(normalize_query(&cleaned_title));
    if !is_placeholder_artist(&cleaned_artist) {
        queries.push(normalize_query(&format!("{cleaned_title} {cleaned_artist}")));
    }
    // 3. "Artist - Song" split: YouTube titles often lead with the artist
    // ("Backstreet Boys - I Want It That Way"). Split on the first " - "
    // (or bare "-") and try the song half with, then without, the artist.
    if let Some((left, right)) = split_artist_song(&cleaned_title) {
        queries.push(normalize_query(&format!("{right} {left}")));
        // The song part alone (the extracted artist may be wrong).
        queries.push(normalize_query(&right));
        // Reversed split in case the form is "Song - Artist".
        queries.push(normalize_query(&format!("{left} {right}")));
    }
    for q in queries {
        if q.trim().is_empty() {
            continue;
        }
        let search_result = agent.get(search_url).query("q", &q).call();
        match search_result {
            Ok(mut response) => {
                match response.body_mut().read_json::<Vec<LrcLibSearchItem>>() {
                    Ok(items) => {
                        if let Some(outcome) =
                            pick_best_search_result(&items, duration, &cleaned_title, &cleaned_artist)
                        {
                            return outcome;
                        }
                    }
                    Err(e) => last_error = Some(format!("Lyrics error: {e}")),
                }
            }
            Err(e) => {
                let err = format!("Lyrics error: {e}");
                // HTTP 429 (rate limit): stop immediately — hammering the
                // API again this session only extends the ban. Every later
                // query would return 429 anyway.
                if is_rate_limit_error(&err) {
                    return LyricsFetch::Error(err);
                }
                last_error = Some(err);
            }
        }
    }
    // HTTP-level failure beats a plain "not found" so errors stay visible.
    match last_error {
        Some(err) => LyricsFetch::Error(err),
        None => LyricsFetch::NotFound,
    }
}

/// In-memory cache of online-lyrics results, kept both by track id (for the
/// fast in-session path) and by stable key (for persistence across restarts).
pub struct OnlineLyricsCache {
    cache: std::collections::HashMap<u32, Lyrics>,
    by_key: std::collections::HashMap<String, Lyrics>,
}

impl Default for OnlineLyricsCache {
    fn default() -> Self {
        Self {
            cache: std::collections::HashMap::new(),
            by_key: std::collections::HashMap::new(),
        }
    }
}

impl OnlineLyricsCache {
    pub fn get(&self, track_id: u32) -> Option<&Lyrics> {
        self.cache.get(&track_id)
    }

    pub fn insert(&mut self, track_id: u32, lyrics: Lyrics) {
        self.cache.insert(track_id, lyrics);
    }

    /// Insert under a stable key (used when restoring persisted entries).
    pub fn insert_key(&mut self, key: String, lyrics: Lyrics) {
        self.by_key.insert(key, lyrics);
    }

    /// Look up by stable key.
    pub fn get_key(&self, key: &str) -> Option<&Lyrics> {
        self.by_key.get(key)
    }

    /// Persistable entries (key, lyrics) from the stable-key table.
    pub fn entries(&self) -> impl Iterator<Item = (&String, &Lyrics)> {
        self.by_key.iter()
    }
}


/// `song.mp3` -> `song.lrc` in the same folder.
fn lrc_sibling(path: &Path) -> Option<std::path::PathBuf> {
    let stem = path.file_stem()?;
    let mut sibling = path.parent()?.to_path_buf();
    sibling.push(stem);
    sibling.set_extension("lrc");
    sibling.exists().then_some(sibling)
}

/// Parse LRC text with `[mm:ss.xx]` timestamps. Lines without a valid
/// timestamp are skipped; multiple timestamps on one line each emit a copy.
pub fn parse_lrc(text: &str) -> Vec<LyricLine> {
    let mut lines: Vec<LyricLine> = Vec::new();
    for raw in text.lines() {
        let raw = raw.trim_start();
        // Consume every leading [mm:ss.xx] tag on the line.
        let mut times: Vec<Duration> = Vec::new();
        let mut rest = raw;
        while rest.starts_with('[') {
            let Some(end) = rest.find(']') else { break };
            let inner = &rest[1..end];
            if let Some(time) = parse_timestamp(inner) {
                times.push(time);
            } else if !times.is_empty() || !inner.contains(':') {
                // Metadata tags like [ti:title] or [by:author] — skip.
                if times.is_empty() {
                    break;
                }
            }
            rest = &rest[end + 1..];
        }
        let text = rest.trim();
        if text.is_empty() {
            continue;
        }
        for time in times {
            lines.push(LyricLine {
                time,
                text: text.to_owned(),
            });
        }
    }
    lines.sort_by_key(|l| l.time);
    lines
}

/// Parse `mm:ss`, `mm:ss.xx`, or `mm:ss:xx` (some writers use colons).
fn parse_timestamp(s: &str) -> Option<Duration> {
    let mut parts = s.splitn(2, ':');
    let mins: u64 = parts.next()?.parse().ok()?;
    let rest = parts.next()?;
    // Seconds and optional fractional part (`ss.xx` or `ss,xx`).
    let rest = rest.replace(',', ".");
    let mut sec_parts = rest.splitn(2, '.');
    let secs: f64 = sec_parts.next()?.parse().ok()?;
    let frac: f64 = sec_parts
        .next()
        .and_then(|f| f.parse::<f64>().ok())
        .map(|f| f / 10f64.powi(f.to_string().len() as i32))
        .unwrap_or(0.0);
    let total = mins as f64 * 60.0 + secs + frac;
    if total.is_finite() && total >= 0.0 {
        Some(Duration::from_secs_f64(total))
    } else {
        None
    }
}

/// Index of the active line for a playback position (the last line whose
/// time has been reached), or `None` before the first line.
pub fn active_line_index(lines: &[LyricLine], pos: Duration) -> Option<usize> {
    lines.partition_point(|l| l.time <= pos).checked_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_lrc() {
        let text = "[ti:Title]\n[00:08.00]City lights spill\n[00:14.50]I count the streetcars\n[01:02]Every window\n";
        let lines = parse_lrc(text);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].time, Duration::from_secs(8));
        assert_eq!(lines[1].time, Duration::from_millis(14500));
        assert_eq!(lines[2].time, Duration::from_secs(62));
        assert_eq!(lines[0].text, "City lights spill");
    }

    #[test]
    fn skips_untimestamped_lines() {
        let text = "no timestamp here\n[00:05.00]real line\nplain text again\n";
        let lines = parse_lrc(text);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "real line");
    }

    #[test]
    fn handles_multi_tags_per_line() {
        let text = "[00:10.00][00:50.00]repeated line\n";
        let lines = parse_lrc(text);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1].time, Duration::from_secs(50));
    }

    #[test]
    fn active_line_index_tracks_position() {
        let lines = parse_lrc("[00:05.00]a\n[00:10.00]b\n[00:15.00]c\n");
        assert_eq!(active_line_index(&lines, Duration::from_secs(3)), None);
        assert_eq!(active_line_index(&lines, Duration::from_secs(5)), Some(0));
        assert_eq!(active_line_index(&lines, Duration::from_secs(12)), Some(1));
        assert_eq!(active_line_index(&lines, Duration::from_secs(99)), Some(2));
    }

    #[test]
    fn timestamp_formats() {
        assert_eq!(parse_timestamp("00:08"), Some(Duration::from_secs(8)));
        assert_eq!(parse_timestamp("01:02.5"), Some(Duration::from_millis(62500)));
        assert_eq!(parse_timestamp("00:08,25"), Some(Duration::from_millis(8250)));
        assert_eq!(parse_timestamp("bad"), None);
        assert_eq!(parse_timestamp("mm:ss"), None);
    }
}

#[cfg(test)]
mod title_tests {
    use super::clean_search_title;

    #[test]
    fn strips_quotes_and_official_suffixes() {
        assert_eq!(
            clean_search_title("“Golden” Official Lyric Video | KPop Demon Hunters | Sony Animation"),
            "Golden"
        );
    }

    #[test]
    fn keeps_normal_titles_intact() {
        assert_eq!(clean_search_title("Neon Corridor"), "Neon Corridor");
        assert_eq!(clean_search_title("Back In Black"), "Back In Black");
    }

    #[test]
    fn cuts_parens_and_brackets_with_keywords() {
        assert_eq!(
            clean_search_title("Bohemian Rhapsody (Official Video)"),
            "Bohemian Rhapsody"
        );
        assert_eq!(
            clean_search_title("Lemon [MV Audio]"),
            "Lemon"
        );
    }

    #[test]
    fn keeps_dash_when_not_junk() {
        // "A-less" has a dash but no junk keyword: keep it.
        assert_eq!(clean_search_title("Half-Life Soundtrack"), "Half-Life Soundtrack");
    }

    #[test]
    fn extracts_secondary_segment_ignoring_noise() {
        use super::secondary_segment;
        assert_eq!(
            secondary_segment("Golden Official Lyric Video | KPop Demon Hunters | Sony Animation"),
            Some("KPop Demon Hunters".to_owned())
        );
        // All noise: no secondary segment.
        assert_eq!(secondary_segment("Golden | Official Audio | Sony Pictures Animation"), None);
    }

    #[test]
    fn normalizes_double_spaces_and_placeholders() {
        use super::{is_placeholder_artist, normalize_query};
        assert_eq!(normalize_query("One Direction  Night Changes"), "One Direction Night Changes");
        assert!(is_placeholder_artist("Unknown Artist"));
        assert!(is_placeholder_artist(""));
        assert!(!is_placeholder_artist("One Direction"));
    }

    #[test]
    fn cleans_artist_too() {
        assert_eq!(clean_search_title("Sia ““Unstoppable””"), "Sia Unstoppable");
    }

    #[test]
    fn strips_paren_junk_tags_anywhere() {
        // Junk tags are removed wherever they appear, kept tags survive.
        assert_eq!(
            clean_search_title("I Want It That Way (Official HD Video)"),
            "I Want It That Way"
        );
        assert_eq!(
            clean_search_title("Song [MV] (Audio) with (Live) tag"),
            "Song with (Live) tag"
        );
        assert_eq!(
            clean_search_title("Dynamite [4K] (Sub Español)"),
            "Dynamite"
        );
    }

    #[test]
    fn strips_chinese_and_cover_tags() {
        assert_eq!(clean_search_title("忘情水 (歌詞版)"), "忘情水");
        assert_eq!(clean_search_title("忘情水【動態歌詞】"), "忘情水");
        assert_eq!(clean_search_title("Hello (Official Audio)"), "Hello");
        assert_eq!(clean_search_title("Yesterday Once More Cover"), "Yesterday Once More");
    }

    #[test]
    fn splits_artist_song_on_hyphen() {
        use super::split_artist_song;
        let (artist, song) = split_artist_song("Backstreet Boys - I Want It That Way").unwrap();
        assert_eq!(artist, "Backstreet Boys");
        assert_eq!(song, "I Want It That Way");
        // Single-word halves without the spaced separator: no split.
        assert!(split_artist_song("Half-Life").is_none());
    }
}
