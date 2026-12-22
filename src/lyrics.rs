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
pub struct LyricWord {
    pub text: String,
    pub start_secs: f32,
    pub end_secs: f32,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct LyricLine {
    pub time: Duration,
    pub text: String,
    #[serde(default)]
    pub words: Option<Vec<LyricWord>>,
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

/// Meaningful version/variant qualifiers that must be preserved in titles
/// and enforced when matching LRCLIB results.
const VARIANT_QUALIFIERS: [&str; 8] = [
    "alternate", "acoustic", "live", "remix", "instrumental", "demo", "cover", "version",
];

/// Return the first meaningful variant qualifier present in `title`, if any.
fn extract_variant_qualifier(title: &str) -> Option<&'static str> {
    let lower = title.to_lowercase();
    VARIANT_QUALIFIERS
        .iter()
        .copied()
        .find(|q| lower.contains(q))
}

/// Remove bracketed junk tags — `(Lyrics)`, `(Official Video)`,
/// `(Official HD Video)`, `(Audio)`, `[MV]`, `[4K]`, `(Sub Español)` —
/// from a title, repeatedly for both bracket styles. Meaningful
/// qualifiers like `(Alternate Lyrics)`, `(Remix)`, `(Live)`, `(Cover)`
/// are kept.
fn strip_junk_tags(title: &str) -> String {
    let is_junk_tag = |inner: &str| -> bool {
        let lower = inner.to_lowercase();
        if VARIANT_QUALIFIERS.iter().any(|q| lower.contains(q)) {
            return false;
        }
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

/// Convert a fetch outcome to its `Lyrics` representation (for validation
/// helpers that inspect the lyric body).
fn to_lyrics(fetch: &LyricsFetch) -> Lyrics {
    match fetch {
        LyricsFetch::Found(lines) => Lyrics::Synced(lines.clone()),
        LyricsFetch::Plain(text) => Lyrics::Plain(text.clone()),
        LyricsFetch::NotFound => Lyrics::None,
        LyricsFetch::Error(e) => Lyrics::Error(e.clone()),
    }
}

/// CJK body gate (final validation, applied to EVERY lookup path): when
/// the queried track title contains CJK characters, a lyric body made of
/// pure ASCII is by definition a different (English) song — e.g. Tenille
/// Townes' "The Most Beautiful Things" served for "美麗之最 - The Most
/// Beautiful" — and is hard-rejected no matter how close the duration is.
fn lyrics_pass_cjk_gate(wanted_title: &str, lyrics: &Lyrics) -> bool {
    if !has_cjk(wanted_title) {
        return true;
    }
    let body = match lyrics {
        Lyrics::Synced(lines) => lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        Lyrics::Plain(text) => text.clone(),
        _ => return true,
    };
    has_cjk(&body)
}

/// Public wrapper so the app layer can test for CJK characters (bilingual
/// title handling in the lyrics dispatch path).
pub fn has_cjk_public(s: &str) -> bool {
    has_cjk(s)
}

/// True when the string contains CJK ideographs / kana / fullwidth forms.
/// Used to detect bilingual "ChineseTitle - EnglishTitle" album tracks so
/// the lookup can prefer the CJK title and reject generic-English matches.
fn has_cjk(s: &str) -> bool {
    s.chars().any(|c| {
        let u = c as u32;
        (0x4E00..=0x9FFF).contains(&u)      // CJK Unified Ideographs
            || (0x3400..=0x4DBF).contains(&u) // Extension A
            || (0xF900..=0xFAFF).contains(&u) // Compatibility Ideographs
            || (0x3040..=0x30FF).contains(&u) // Hiragana / Katakana
            || (0xAC00..=0xD7AF).contains(&u) // Hangul syllables
            || (0x3000..=0x303F).contains(&u) // CJK punctuation
    })
}

/// Token-overlap artist match: at least one normalized token (>= 2 chars)
/// of the wanted artist appears in the candidate artist or vice versa.
/// Prevents accepting a random artist just because a Latin subtitle matched.
/// Handles CJK/English aliases: a parenthesized Latin alias inside a CJK
/// artist name ("側田 (Justin Lo)") contributes its own tokens, so it
/// matches a plain "Justin Lo" lookup (and vice versa).
fn artist_tokens_match(wanted: &str, candidate: &str) -> bool {
    let tokens = |s: &str| -> Vec<String> {
        // Expand parenthesized aliases: "側田 (Justin Lo)" -> both the full
        // string AND the inner alias are tokenized.
        let mut sources = vec![s.to_owned()];
        if let (Some(open), Some(close_rel)) = (s.find('('), s.find(')')) {
            if close_rel > open {
                sources.push(s[open + 1..close_rel].to_owned());
            }
        }
        let mut out = Vec::new();
        for src in sources {
            for t in src.split_whitespace() {
                let tok = t
                    .chars()
                    .filter(|c| c.is_alphanumeric())
                    .collect::<String>()
                    .to_lowercase();
                if tok.chars().count() >= 2 {
                    out.push(tok);
                }
            }
        }
        out
    };
    let w = tokens(wanted);
    let c = tokens(candidate);
    if w.is_empty() || c.is_empty() {
        return false;
    }
    w.iter().any(|t| c.contains(t)) || c.iter().any(|t| w.contains(t))
}

/// Strip raw-YouTube MV noise from a title before lyrics lookup:
/// `《...》` CJK title marks, "(Official) MV / Music Video" markers, and
/// bracketed junk. Applied to the song half after the artist-prefix split
/// so a dirty playback title like "側田 Justin Lo - 《美麗之最》Official MV"
/// still searches as "美麗之最".
fn strip_mv_noise(title: &str) -> String {
    let mut out = strip_junk_tags(title);
    // Remove 《...》 / 〈...〉 CJK title brackets wholesale.
    for (open, close) in [('《', '》'), ('〈', '〉')] {
        while let Some(start) = out.find(open) {
            match out[start..].find(close) {
                Some(end_rel) => {
                    let end = start + end_rel + close.len_utf8();
                    out.replace_range(start..end, "");
                }
                None => break,
            }
        }
    }
    // Word-level cut of MV markers ("Official MV", "MV", "Music Video").
    let words: Vec<&str> = out.split_whitespace().collect();
    let is_mv_word = |w: &str| -> bool {
        let wl = w
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase();
        wl == "mv" || wl == "official" || wl == "music" || wl == "video" || wl == "m/v"
    };
    if let Some(cut) = words.iter().position(|w| is_mv_word(w)) {
        if cut > 0 {
            out = words[..cut].join(" ");
        }
    }
    out.trim().to_owned()
}

/// Pick the best `/api/search` result: prefer entries whose trackName /
/// artistName EXACTLY match the requested title/artist (case-insensitive)
/// — this keeps the original-language version of a song and prevents an
/// English track from swapping to a translated/alternate-language entry —
/// then rank the remaining candidates by duration closeness. Entries with
/// synced lyrics always win over plain-text ones at the same tier.
/// Returns `None` when the list holds nothing usable.
///
/// Candidate sanity validation: when the wanted title contains CJK, every
/// non-exact candidate must pass artist-token matching plus a 12-second
/// duration tolerance, and a pure-ASCII (English) candidate additionally
/// requires BOTH tight artist and duration agreement — so a bilingual
/// "Chinese - English" track never resolves to an unrelated English song
/// that merely shares the subtitle. Candidates failing validation are
/// rejected outright (no lyrics beats wrong lyrics).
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
    let wanted_has_cjk = has_cjk(wanted_title);
    let can_verify_artist = !wanted_artist.trim().is_empty();
    // Reject candidates whose duration differs by more than 8 s when both
    // durations are known (tightened from 12 s: Tenille Townes'
    // "The Most Beautiful Things" sits ~10-13 s from Justin Lo's
    // "美麗之最" and must never pass).
    let duration_within = |item: &LrcLibSearchItem, tol: f64| -> bool {
        item.duration.map(|d| (d - target).abs() <= tol).unwrap_or(false)
    };
    let wanted_qual: Option<&str> = extract_variant_qualifier(wanted_title);
    let passes_validation = |item: &LrcLibSearchItem| -> bool {
        if let Some(q) = wanted_qual {
            let item_title = item.trackName.as_deref().unwrap_or("").to_lowercase();
            if !item_title.contains(q) {
                return false;
            }
        }
        if !wanted_has_cjk {
            return true;
        }
        let item_title = item.trackName.as_deref().unwrap_or("");
        let item_artist = item.artistName.as_deref().unwrap_or("");
        let artist_ok = can_verify_artist && artist_tokens_match(wanted_artist, item_artist);
        let item_cjk = has_cjk(item_title);
        if item_cjk {
            // CJK-titled candidate: artist must match; duration (when the
            // candidate carries one) must be within 8 s.
            artist_ok && item.duration.map(|d| (d - target).abs() <= 8.0).unwrap_or(true)
        } else {
            // Pure-ASCII English candidate for a CJK query: accept ONLY
            // with BOTH tight artist and duration agreement.
            artist_ok && duration_within(item, 8.0)
        }
    };
    // 0 = exact artist+title, 1 = exact title only, 2 = qualifier match, 3 = everything else.
    let match_tier = |item: &LrcLibSearchItem| -> u8 {
        let item_title = item.trackName.as_deref().unwrap_or("");
        let title_ok = norm(item_title) == want_title;
        let artist_ok = item
            .artistName
            .as_deref()
            .map(|a| norm(a) == want_artist)
            .unwrap_or(false);
        if title_ok {
            return if artist_ok { 0 } else { 1 };
        }
        if let Some(q) = wanted_qual {
            if item_title.to_lowercase().contains(q) {
                return if artist_ok { 1 } else { 2 };
            }
            return 4;
        }
        3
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
        .filter(|i| passes_validation(i))
        .collect();
    synced.sort_by_key(|i| rank(i));
    for item in synced {
        if let Some(lines) = parse_lrc_response(item.syncedLyrics.as_deref().unwrap_or("")) {
            let found = LyricsFetch::Found(lines);
            // Final body gate: a candidate that slipped through title-based
            // checks but whose LYRIC BODY is pure-ASCII English for a CJK
            // query is a wrong-song match — reject, keep searching.
            if lyrics_pass_cjk_gate(wanted_title, &to_lyrics(&found)) {
                return Some(found);
            }
        }
    }
    // 2. No synced version anywhere: best plain lyrics instead.
    let mut plain: Vec<&LrcLibSearchItem> = items
        .iter()
        .filter(|i| i.plainLyrics.as_deref().is_some_and(|t| !t.trim().is_empty()))
        .filter(|i| passes_validation(i))
        .collect();
    plain.sort_by_key(|i| rank(i));
    if let Some(item) = plain.first() {
        let text = item.plainLyrics.as_deref().unwrap_or("").trim().to_owned();
        let found = LyricsFetch::Plain(text);
        if lyrics_pass_cjk_gate(wanted_title, &to_lyrics(&found)) {
            return Some(found);
        }
        // Rejected by the body gate: nothing else in the list passed —
        // return None so the caller treats this query as no-match.
        return None;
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
/// result with non-empty `syncedLyrics`.
///
/// Two final tiers for niche / regional songs:
/// a) LRCLIB fuzzy search with YouTube noise stripped from the title
///    (bracket groups `() [] \u{3010}\u{3011}` and `|` suffixes), picking the
///    result whose duration is within +/- 10 seconds.
/// b) When the track is a YouTube stream (`video_id` + yt-dlp command
///    supplied), fetch manual/auto `.vtt` subtitles via yt-dlp and parse
///    them into synced lines.
/// Runs on a background thread only. Every exit path returns a
/// `LyricsFetch` outcome so the `Searching` state always resolves visibly.
pub fn fetch_online(
    title: &str,
    artist: &str,
    duration: Duration,
    video_id: Option<&str>,
    ytdlp: Option<&crate::youtube::CommandTemplate>,
) -> LyricsFetch {
    let agent = lrc_agent();
    // Raw playback titles ("側田 Justin Lo - 《美麗之最》Official MV") carry
    // MV noise that poisons every search tier; strip it BEFORE any
    // cleaning/splitting so lookups run against the clean song name.
    let title = &strip_mv_noise(title);
    let cleaned_title = clean_search_title(title);
    let cleaned_artist = clean_search_title(artist);
    let wanted_qual = extract_variant_qualifier(&cleaned_title);
    let mut last_error: Option<String> = None;

    // Candidate (title, artist) pairs, best first: the cleaned pair, then
    // the "Artist - Song" split embedded in the title (its song half with
    // the extracted artist, then song-only).
    let mut get_pairs: Vec<(String, String)> = Vec::new();
    let raw_title = title.trim().to_owned();
    if !is_placeholder_artist(&cleaned_artist) {
        if !raw_title.is_empty() && raw_title != cleaned_title {
            get_pairs.push((raw_title, cleaned_artist.clone()));
        }
        get_pairs.push((cleaned_title.clone(), cleaned_artist.clone()));
    }
    if let Some((embedded_artist, song)) = split_artist_song(&cleaned_title) {
        if !is_placeholder_artist(&embedded_artist) {
            get_pairs.push((song.clone(), embedded_artist.clone()));
        }
    }
    // Bilingual "CJKTitle - LatinTitle": query the CJK half with the REAL
    // artist first — the generic split above would pair the Latin subtitle
    // with the CJK half treated as an artist, which can never match.
    if let Some((cjk_half, _latin)) = has_cjk(&cleaned_title)
        .then(|| split_artist_song(&cleaned_title))
        .flatten()
        .filter(|(left, right)| has_cjk(left) && !has_cjk(right))
    {
        if !is_placeholder_artist(&cleaned_artist) {
            get_pairs.insert(0, (cjk_half, cleaned_artist.clone()));
        }
    }
    for (track_name, artist_name) in &get_pairs {
        // /api/get does server-side best-match fallback without returning
        // trackName, so skip it when a version qualifier must be verified.
        if wanted_qual.is_some() {
            break;
        }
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
                                let found = LyricsFetch::Found(lines);
                                // /api/get does server-side best-match
                                // fallback when the exact (track, artist,
                                // duration) triple is unknown — which is
                                // exactly how an unrelated pure-English
                                // track (Tenille Townes) came back for a
                                // CJK title. Every /api/get result for a
                                // CJK title passes the same CJK body gate.
                                if lyrics_pass_cjk_gate(title, &to_lyrics(&found)) {
                                    return found;
                                }
                                // Rejected: fall through to the search
                                // tier, which validates artist + duration.
                                last_error =
                                    Some("Lyrics error: /api/get CJK gate rejection".to_owned());
                            }
                        }
                    }
                    Err(e) => {
                        let msg = format!("Lyrics error: {e}");
                        if !msg.contains("http status: 400") && !msg.contains("400") {
                            last_error = Some(msg);
                        }
                    }
                }
            }
            Err(e) => {
                let err = format!("Lyrics error: {e}");
                if is_rate_limit_error(&err) {
                    return LyricsFetch::Error(err);
                }
                if !err.contains("http status: 400") && !err.contains("400") {
                    last_error = Some(err);
                }
            }
        }
    }

    // 2. Search fallback: "<title> <secondary segment>" first (best match),
    // then the plain title, then "<title> <artist>" for real artists, then
    // the split "Artist - Song" form when the title embeds both.
    //
    // Bilingual "CJKTitle - LatinTitle" album tracks (e.g.
    // "美麗之最 - The Most Beautiful"): the CJK half is the REAL song name
    // and the Latin half is just a translated subtitle. Searching the bare
    // English subtitle alone matches an unrelated English song, so when the
    // title has CJK the CJK half leads every query and the Latin-subtitle-
    // only query is never issued.
    let search_url = "https://lrclib.net/api/search";
    let mut queries: Vec<String> = Vec::new();
    let bilingual_split = if has_cjk(&cleaned_title) {
        split_artist_song(&cleaned_title).filter(|(left, right)| {
            has_cjk(left) && !has_cjk(right)
        })
    } else {
        None
    };
    if let Some(segment) = secondary_segment(title) {
        queries.push(normalize_query(&format!("{cleaned_title} {segment}")));
    }
    if let Some((cjk_half, latin_half)) = &bilingual_split {
        // CJK-first: the CJK title alone, then "CJK + artist", then
        // "CJK + Latin subtitle" (never the Latin half on its own).
        queries.push(normalize_query(cjk_half));
        if !is_placeholder_artist(&cleaned_artist) {
            queries.push(normalize_query(&format!("{cjk_half} {cleaned_artist}")));
        }
        queries.push(normalize_query(&format!("{cjk_half} {latin_half}")));
    } else {
        queries.push(normalize_query(&cleaned_title));
        if !is_placeholder_artist(&cleaned_artist) {
            queries.push(normalize_query(&format!("{cleaned_title} {cleaned_artist}")));
        }
    }
    // 3. "Artist - Song" split: YouTube titles often lead with the artist
    // ("Backstreet Boys - I Want It That Way"). Split on the first " - "
    // (or bare "-") and try the song half with, then without, the artist.
    // Skipped for bilingual CJK-Latin titles — the generic split queries
    // would search the bare English subtitle, exactly the wrong-song trap
    // handled by the bilingual branch above.
    if bilingual_split.is_none() {
        if let Some((left, right)) = split_artist_song(&cleaned_title) {
            queries.push(normalize_query(&format!("{right} {left}")));
            // The song part alone (the extracted artist may be wrong).
            queries.push(normalize_query(&right));
            // Reversed split in case the form is "Song - Artist".
            queries.push(normalize_query(&format!("{left} {right}")));
        }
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
    // Tier a) LRCLIB fuzzy search: strip YouTube noise from the title and
    // query the plain cleaned title, accepting the result whose duration is
    // closest within +/- 10 seconds (synced first, then plain). Regional
    // and niche tracks often only match without their bracket qualifiers.
    let noise_free = strip_youtube_noise(&cleaned_title);
    if wanted_qual.is_none() && !noise_free.is_empty() && noise_free != normalize_query(&cleaned_title) {
        if let Ok(mut response) = agent.get(search_url).query("q", &noise_free).call() {
            if let Ok(items) = response.body_mut().read_json::<Vec<LrcLibSearchItem>>() {
                if let Some(outcome) =
                    pick_fuzzy_result(&items, duration, &noise_free)
                {
                    return outcome;
                }
            }
        }
    }

    // Tier b) YouTube subtitles: manual/auto .vtt via yt-dlp, parsed into
    // synced lines. Only for YouTube streams with a resolvable yt-dlp.
    // The CJK gate applies: an English caption track must never serve a
    // CJK song (the same wrong-song failure, via a different provider).
    if let (Some(video_id), Some(cmd)) = (video_id, ytdlp) {
        if !video_id.is_empty() {
            if let Some(lines) = fetch_youtube_subtitles(cmd, video_id) {
                let found = LyricsFetch::Found(lines);
                if lyrics_pass_cjk_gate(title, &to_lyrics(&found)) {
                    return found;
                }
            }
        }
    }

    // Tier c) YouTube Music InnerTube (WEB_REMIX): ask the /next endpoint
    // for the track's Lyrics tab browseId (MPLYt_...), then /browse it and
    // read the description shelf's text runs as unsynced lyrics. This finds
    // lyrics for regional/niche tracks LRCLIB has never heard of, with
    // plain HTTP - no yt-dlp needed.
    if let Some(video_id) = video_id {
        if !video_id.is_empty() {
            if let Some(plain) = fetch_ytmusic_lyrics(video_id) {
                let found = LyricsFetch::Plain(plain);
                if lyrics_pass_cjk_gate(title, &to_lyrics(&found)) {
                    return found;
                }
            }
        }
    }

    // All tiers exhausted: report a clean not-found (the caller renders
    // "No lyrics available" instead of a raw HTTP error when the failures
    // were plain 404s).
    match last_error {
        Some(err) => {
            if err.contains("404") || err.to_lowercase().contains("not found") {
                LyricsFetch::NotFound
            } else {
                LyricsFetch::Error(err)
            }
        }
        None => LyricsFetch::NotFound,
    }
}

/// Fuzzy-search picker: among LRCLIB /api/search results for the
/// noise-stripped title, take the synced-lyrics entry whose duration is
/// within +/- 10 seconds of the track (closest wins); fall back to a plain
/// lyrics entry under the same window. Title prefix overlap is required so
/// an identically-titled different song rarely wins.
fn pick_fuzzy_result(
    items: &[LrcLibSearchItem],
    track_duration: Duration,
    wanted_title: &str,
) -> Option<LyricsFetch> {
    let target = track_duration.as_secs_f64();
    let norm = |s: &str| -> String {
        s.trim().to_lowercase().chars().filter(|c| c.is_alphanumeric() || c.is_whitespace()).collect()
    };
    let want = norm(wanted_title);
    // CJK validation (shared with pick_best_search_result): a CJK query
    // rejects pure-ASCII English candidates unless BOTH the artist matches
    // tightly and the duration is within 12 s. The fuzzy tier has no artist
    // context, so a Latin candidate can never satisfy both checks here and
    // is rejected — wrong English lyrics for a CJK song are worse than none.
    let wanted_has_cjk = has_cjk(wanted_title);
    let script_ok = |item: &LrcLibSearchItem| -> bool {
        !wanted_has_cjk || has_cjk(item.trackName.as_deref().unwrap_or(""))
    };
    let title_overlap = |item: &LrcLibSearchItem| -> bool {
        item.trackName
            .as_deref()
            .map(|t| {
                let n = norm(t);
                n.starts_with(&want) || want.starts_with(&n)
            })
            .unwrap_or(false)
    };
    let within_window = |item: &LrcLibSearchItem| -> bool {
        item.duration
            .map(|d| (d - target).abs() <= 10.0)
            .unwrap_or(false)
    };
    let mut synced: Vec<&LrcLibSearchItem> = items
        .iter()
        .filter(|i| {
            i.syncedLyrics.as_deref().is_some_and(|t| !t.trim().is_empty())
                && title_overlap(i)
                && within_window(i)
                && script_ok(i)
        })
        .collect();
    synced.sort_by_key(|i| {
        i.duration.map(|d| (d - target).abs().round() as u64).unwrap_or(u64::MAX)
    });
    for item in synced {
        if let Some(lines) = parse_lrc_response(item.syncedLyrics.as_deref().unwrap_or("")) {
            return Some(LyricsFetch::Found(lines));
        }
    }
    let mut plain: Vec<&LrcLibSearchItem> = items
        .iter()
        .filter(|i| {
            i.plainLyrics.as_deref().is_some_and(|t| !t.trim().is_empty())
                && title_overlap(i)
                && within_window(i)
                && script_ok(i)
        })
        .collect();
    plain.sort_by_key(|i| {
        i.duration.map(|d| (d - target).abs().round() as u64).unwrap_or(u64::MAX)
    });
    plain.first().map(|item| {
        LyricsFetch::Plain(item.plainLyrics.as_deref().unwrap_or("").trim().to_owned())
    })
}

/// In-memory cache of online-lyrics results, kept both by track id (for the
/// fast in-session path) and by stable key (for persistence across restarts).
/// Both maps are capped: evicting an entry only costs a re-fetch if that
/// track's lyrics are opened again (results are also persisted to disk).
pub struct OnlineLyricsCache {
    cache: std::collections::HashMap<u32, Lyrics>,
    by_key: std::collections::HashMap<String, Lyrics>,
}

/// Maximum cached lyric entries per key table (a lyric entry is a few KB).
/// Cap per lyrics-cache table (a synced entry is a few KB). 40 x ~4 KB
/// x 2 tables = ~320 KB — lyrics re-fetch from disk (state.json) is
/// instant, so a larger resident set buys nothing.
const MAX_LYRICS_CACHE_ENTRIES: usize = 40;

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
        while self.cache.len() > MAX_LYRICS_CACHE_ENTRIES {
            let Some(victim) = self.cache.keys().next().cloned() else {
                break;
            };
            self.cache.remove(&victim);
        }
    }

    /// Insert under a stable key (used when restoring persisted entries).
    pub fn insert_key(&mut self, key: String, lyrics: Lyrics) {
        self.by_key.insert(key, lyrics);
        while self.by_key.len() > MAX_LYRICS_CACHE_ENTRIES {
            let Some(victim) = self.by_key.keys().next().cloned() else {
                break;
            };
            self.by_key.remove(&victim);
        }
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
/// Strip common YouTube noise from a song title for fuzzy lyrics lookup:
/// text inside `()`, `[]`, brackets like `【】`/`《》`/`（）`, and trailing
/// `| ...` separators. Keeps the core song title only.
pub fn strip_youtube_noise(title: &str) -> String {
    let mut out = title.to_owned();
    for (open, close) in [
        ('(', ')'),
        ('[', ']'),
        ('\u{3010}', '\u{3011}'),
        ('\u{300a}', '\u{300b}'),
        ('\u{ff08}', '\u{ff09}'),
        ('\u{ff3b}', '\u{ff3d}'),
    ] {
        while let Some(start) = out.find(open) {
            match out[start..].find(close) {
                Some(end_rel) => {
                    let end = start + end_rel + close.len_utf8();
                    out.replace_range(start..end, "");
                }
                None => break,
            }
        }
    }
    if let Some(pos) = out.find('|') {
        out.truncate(pos);
    }
    out.trim().to_owned()
}

/// One parsed WebVTT cue in progress.
struct VttCue {
    start: Duration,
    text: String,
}

/// Parse a WebVTT subtitle file into timed lyric lines: skips the header,
/// NOTE/STYLE blocks and cue ids; reads `-->` timing lines and their text
/// until a blank line. Inline tags and sound-effect noise are cleaned.
fn parse_vtt(body: &str) -> Vec<LyricLine> {
    let mut out: Vec<LyricLine> = Vec::new();
    let mut current: Option<VttCue> = None;
    for raw in body.lines() {
        let line = raw.trim();
        if line.starts_with("WEBVTT") || line.is_empty() {
            if let Some(cue) = current.take() {
                if !cue.text.is_empty() {
                    out.push(LyricLine { time: cue.start, text: cue.text, words: None });
                }
            }
            continue;
        }
        if line.starts_with("NOTE") || line.starts_with("STYLE") || line.starts_with("REGION") {
            current = None;
            continue;
        }
        if line.contains("-->") {
            let start_str = line.split("-->").next().unwrap_or("").trim();
            if let Some(start) = parse_vtt_timestamp(start_str) {
                current = Some(VttCue { start, text: String::new() });
            }
            continue;
        }
        if line.parse::<u64>().is_ok() && current.is_none() {
            continue;
        }
        if let Some(cue) = &mut current {
            let mut text = String::new();
            let mut in_tag = false;
            for ch in line.chars() {
                match ch {
                    '<' => in_tag = true,
                    '>' => in_tag = false,
                    c if !in_tag => text.push(c),
                    _ => {}
                }
            }
            // YouTube caption lyrics wrap every line in musical-note
            // marks: strip leading/trailing occurrences so the lyrics
            // panel shows clean text.
            let text = text
                .trim_matches(|c: char| c == '\u{266a}' || c == '\u{266b}' || c.is_whitespace())
                .trim();
            let lower = text.to_lowercase();
            if text.is_empty()
                || lower == "[music]"
                || lower == "[applause]"
                || lower == "[laughter]"
            {
                continue;
            }
            if out.last().map(|l: &LyricLine| l.text == text).unwrap_or(false)
                && cue.text.is_empty()
            {
                continue;
            }
            if !cue.text.is_empty() {
                cue.text.push(' ');
            }
            cue.text.push_str(text);
        }
    }
    if let Some(cue) = current.take() {
        if !cue.text.is_empty() {
            out.push(LyricLine { time: cue.start, text: cue.text, words: None });
        }
    }
    out
}

/// Parse `hh:mm:ss.mmm` / `mm:ss.mmm` (VTT uses a dot fraction).
fn parse_vtt_timestamp(s: &str) -> Option<Duration> {
    let parts: Vec<&str> = s.split(':').collect();
    let (h, m, sec) = match parts.len() {
        3 => (parts[0].parse::<u64>().ok()?, parts[1].parse::<u64>().ok()?, parts[2].to_owned()),
        2 => (0u64, parts[0].parse::<u64>().ok()?, parts[1].to_owned()),
        _ => return None,
    };
    let mut sec_parts = sec.splitn(2, '.');
    let secs: f64 = sec_parts.next()?.parse().ok()?;
    let frac: f64 = sec_parts
        .next()
        .and_then(|f| f.parse::<f64>().ok())
        .map(|f| f / 10f64.powi(f.to_string().len() as i32))
        .unwrap_or(0.0);
    let total = h as f64 * 3600.0 + m as f64 * 60.0 + secs + frac;
    (total.is_finite() && total >= 0.0).then_some(Duration::from_secs_f64(total))
}

/// YouTube-subtitles tier: run yt-dlp to fetch manual or auto-generated
/// subtitles (`--write-subs --write-auto-subs --sub-format vtt`) for the
/// video, parse the newest non-empty `.vtt` beside `video_id`, and delete
/// the temp files. Returns synced lines when any cues parsed. Background
/// thread only (blocks on the yt-dlp process).
pub fn fetch_youtube_subtitles(
    cmd: &crate::youtube::CommandTemplate,
    video_id: &str,
) -> Option<Vec<LyricLine>> {
    let temp_dir = std::env::temp_dir().join("rustify-lyrics");
    let _ = std::fs::create_dir_all(&temp_dir);
    let base = temp_dir.join(video_id);
    let url = format!("https://www.youtube.com/watch?v={video_id}");
    // Manual captions ONLY: --write-auto-subs also downloads YouTube's
    // AUTO-GENERATED multilingual caption tracks, which leaked mixed
    // English/CJK lines ("Oh i can't see anybody..." + "別日夜伴著他") that
    // passed the CJK body gate while being garbage for the song. Manual
    // subs are human-authored and match the audio.
    let output = cmd
        .command()
        .arg("--skip-download")
        .arg("--write-subs")
        .arg("--sub-format")
        .arg("vtt")
        .arg("--no-warnings")
        .arg("--quiet")
        .arg("--no-playlist")
        .arg("-o")
        .arg(base.display().to_string())
        .arg(&url)
        .output()
        .ok()?;
    if !output.status.success() {
        cleanup_vtt(&temp_dir, video_id);
        return None;
    }
    let mut best: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    if let Ok(entries) = std::fs::read_dir(&temp_dir) {
        for e in entries.filter_map(|e| e.ok()) {
            let path = e.path();
            let name = path.file_name().map(|n| n.to_string_lossy().to_owned())?;
            if !name.starts_with(video_id) || !name.ends_with(".vtt") {
                continue;
            }
            let Ok(meta) = e.metadata() else { continue };
            if meta.len() == 0 {
                continue;
            }
            let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            let better = match &best {
                Some((t, _)) => mtime > *t,
                None => true,
            };
            if better {
                best = Some((mtime, path));
            }
        }
    }
    let body = best.and_then(|(_, p)| std::fs::read_to_string(&p).ok());
    cleanup_vtt(&temp_dir, video_id);
    let lines = parse_vtt(&body?);
    (!lines.is_empty()).then_some(lines)
}

/// Remove every temp `<video_id>*.vtt` file (best-effort cleanup).
fn cleanup_vtt(temp_dir: &std::path::Path, video_id: &str) {
    if let Ok(entries) = std::fs::read_dir(temp_dir) {
        for e in entries.filter_map(|e| e.ok()) {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with(video_id) && name.ends_with(".vtt") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}


const YTMUSIC_INNERTUBE_URL: &str = "https://music.youtube.com/youtubei/v1/";
const INNERTUBE_CLIENT_UA: &str = "Mozilla/5.0";
const INNERTUBE_CLIENT_NAME: &str = "WEB_REMIX";
const INNERTUBE_CLIENT_VERSION: &str = "1.20241101.01.00";

/// POST one InnerTube endpoint with the WEB_REMIX context plus an extra
/// top-level JSON key/value (`videoId` or `browseId`). Returns the parsed
/// JSON value; None on any transport/HTTP/parse failure.
fn innertube_post(endpoint: &str, key: &str, value: &str) -> Option<serde_json::Value> {
    let payload = serde_json::json!({
        "context": {
            "client": {
                "clientName": INNERTUBE_CLIENT_NAME,
                "clientVersion": INNERTUBE_CLIENT_VERSION,
            }
        },
        key: value,
    });
    // Reuse the LRCLIB agent builder but with a browser User-Agent, as
    // InnerTube endpoints expect web clients.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        .timeout_global(Some(Duration::from_secs(10)))
        .user_agent(INNERTUBE_CLIENT_UA)
        .build()
        .into();
    let url = format!("{YTMUSIC_INNERTUBE_URL}{endpoint}");
    let mut response = agent
        .post(&url)
        .header("Content-Type", "application/json")
        .send(payload.to_string())
        .ok()?;
    response.body_mut().read_json::<serde_json::Value>().ok()
}

/// Walk a JSON value recursively, feeding every `text` run string to `f`.
fn collect_text_runs(value: &serde_json::Value, f: &mut dyn FnMut(&str)) {
    match value {
        serde_json::Value::String(_) => {}
        serde_json::Value::Array(items) => {
            for item in items {
                collect_text_runs(item, f);
            }
        }
        serde_json::Value::Object(map) => {
            if map.get("text").and_then(|t| t.as_str()).is_some() {
                // A run object: use its text and do not descend further.
                if let Some(t) = map.get("text").and_then(|t| t.as_str()) {
                    f(t);
                }
                return;
            }
            for (_k, v) in map {
                collect_text_runs(v, f);
            }
        }
        _ => {}
    }
}

/// Full WEB_REMIX lyrics lookup: /next to find the Lyrics tab's MPLYt_
/// browseId, then /browse to read the description shelf's text runs.
/// Returns the lyrics as one plain unsynced string, or None when any step
/// comes back empty. Background thread only (blocking HTTP).
pub fn fetch_ytmusic_lyrics(video_id: &str) -> Option<String> {
    // 1. /next: locate the tab titled "Lyrics" and take its browseId
    //    (starts with MPLYt_).
    let next = innertube_post("next", "videoId", video_id)?;
    let tabs = next
        .pointer("/contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer/watchNextTabbedResultsRenderer/tabs")?
        .as_array()?;
    let mut browse_id: Option<String> = None;
    for tab in tabs {
        let renderer = tab.get("tabRenderer")?;
        let title = renderer.get("title").and_then(|t| t.as_str()).unwrap_or("");
        if title.eq_ignore_ascii_case("Lyrics") {
            let id = renderer
                .pointer("/endpoint/browseEndpoint/browseId")
                .and_then(|b| b.as_str())?;
            if id.starts_with("MPLYt_") {
                browse_id = Some(id.to_owned());
            }
            break;
        }
    }
    let browse_id = browse_id?;

    // 2. /browse: read the description shelf's text runs.
    let browse = innertube_post("browse", "browseId", &browse_id)?;
    let shelf = browse
        .pointer("/contents/sectionListRenderer/contents/0/musicDescriptionShelfRenderer/description")?;
    let mut text = String::new();
    collect_text_runs(shelf, &mut |run: &str| {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(run);
    });
    let text = text.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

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
        let (text, words) = parse_inline_word_tags(rest);
        if text.is_empty() {
            continue;
        }
        for time in times {
            lines.push(LyricLine {
                time,
                text: text.clone(),
                words: words.clone(),
            });
        }
    }
    lines.sort_by_key(|l| l.time);
    lines
}

/// Strip inline Enhanced LRC word tags (`<mm:ss.xx>` or `<mm:ss.xxx>`) from a
/// lyric line. If any valid word tags are present, returns `(clean_text, Some(words))`;
/// otherwise returns `(raw.trim().to_owned(), None)`.
fn parse_inline_word_tags(raw: &str) -> (String, Option<Vec<LyricWord>>) {
    let mut clean = String::with_capacity(raw.len());
    let mut tagged_segments: Vec<(f32, String)> = Vec::new();
    let mut rest = raw;
    let mut current_ts: Option<f32> = None;

    while let Some(open) = rest.find('<') {
        let before = &rest[..open];
        if let Some(ts) = current_ts {
            if let Some(last) = tagged_segments.last_mut() {
                last.1.push_str(before);
            } else {
                tagged_segments.push((ts, before.to_owned()));
            }
        }
        clean.push_str(before);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('>') {
            let inner = &after_open[..close];
            if let Some(dur) = parse_timestamp(inner) {
                let secs = dur.as_secs_f32();
                current_ts = Some(secs);
                tagged_segments.push((secs, String::new()));
                rest = &after_open[close + 1..];
                continue;
            }
        }
        // Not a valid `<mm:ss.xx>` tag: keep `<` literally.
        clean.push('<');
        if let Some(last) = tagged_segments.last_mut() {
            last.1.push('<');
        }
        rest = after_open;
    }
    clean.push_str(rest);
    if let Some(last) = tagged_segments.last_mut() {
        last.1.push_str(rest);
    }

    let clean_trimmed = clean.trim().to_owned();
    if tagged_segments.is_empty() {
        return (clean_trimmed, None);
    }

    let mut words = Vec::with_capacity(tagged_segments.len());
    for i in 0..tagged_segments.len() {
        let (start_secs, ref text) = tagged_segments[i];
        let end_secs = tagged_segments
            .get(i + 1)
            .map(|(next_s, _)| *next_s)
            .unwrap_or(start_secs + 0.45);
        if !text.is_empty() {
            words.push(LyricWord {
                text: text.clone(),
                start_secs,
                end_secs: end_secs.max(start_secs + 0.05),
            });
        }
    }
    if words.is_empty() {
        (clean_trimmed, None)
    } else {
        (clean_trimmed, Some(words))
    }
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
