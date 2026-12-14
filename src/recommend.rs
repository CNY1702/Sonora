//! Local taste scoring for the recommendation feed.
//!
//! The engine keeps lightweight counters in `recommendations_cache.json`
//! inside Sonora's data directory (`%APPDATA%\Sonora`, or the current
//! directory when `APPDATA` is unavailable — same convention as
//! `persist.rs`). Likes and complete plays raise an artist's score; early
//! skips lower it. Top-scoring artists are turned into YouTube search
//! queries, whose results are cached and filtered against recently played
//! and skipped tracks so the feed stays fresh.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::youtube::OnlineTrack;

/// File name of the persistence file, placed in the Sonora data directory.
const CACHE_FILE_NAME: &str = "recommendations_cache.json";

/// Maximum number of recently played keys retained.
const RECENT_PLAYED_CAP: usize = 100;

/// Maximum number of candidates returned by [`RecommendationEngine::filter_candidates`].
const CANDIDATE_CAP: usize = 10;

/// Maximum tracks per artist in the recommendation feed (case-insensitive
/// normalization) so no single band dominates the list.
const MAX_TRACKS_PER_ARTIST: usize = 2;

/// Score awarded when the user likes a track.
const LIKE_POINTS: i32 = 5;

/// Score awarded when a track plays to completion.
const COMPLETE_PLAY_POINTS: i32 = 3;

/// Score subtracted when a track is skipped early.
const EARLY_SKIP_POINTS: i32 = -3;

/// On-disk layout of `recommendations_cache.json`.
#[derive(Serialize, Deserialize, Default)]
struct RecommendationCache {
    artist_scores: HashMap<String, i32>,
    recent_played_keys: Vec<String>,
    skipped_keys: HashSet<String>,
    cached_queries: Vec<String>,
    cached_results: Vec<OnlineTrack>,
    last_updated_epoch: u64,
    /// Cached "Trending Now" chart tracks (6-hour TTL).
    #[serde(default)]
    trending_tracks: Vec<OnlineTrack>,
    #[serde(default)]
    trending_updated_epoch: u64,
}

/// Local taste model + query/result cache for the recommendation feed.
#[derive(Default)]
pub struct RecommendationEngine {
    artist_scores: HashMap<String, i32>,
    recent_played_keys: VecDeque<String>,
    skipped_keys: HashSet<String>,
    cached_queries: Vec<String>,
    cached_results: Vec<OnlineTrack>,
    last_updated_epoch: u64,
    /// Cached "Trending Now" chart tracks (6-hour TTL).
    trending_tracks: Vec<OnlineTrack>,
    trending_updated_epoch: u64,
}

/// A recommendation query result row — reuses the online search struct so
/// callers can feed candidates straight into the existing player pipeline.
pub type SearchTrackResult = OnlineTrack;

impl RecommendationEngine {
    /// Load the cache from disk, returning an empty engine when the file is
    /// missing or unreadable.
    pub fn load() -> Self {
        match std::fs::read_to_string(cache_path()) {
            Ok(text) => match serde_json::from_str::<RecommendationCache>(&text) {
                Ok(cache) => RecommendationEngine {
                    artist_scores: cache.artist_scores,
                    recent_played_keys: cache.recent_played_keys.into_iter().collect(),
                    skipped_keys: cache.skipped_keys,
                    cached_queries: cache.cached_queries,
                    cached_results: cache.cached_results,
                    last_updated_epoch: cache.last_updated_epoch,
                    trending_tracks: cache.trending_tracks,
                    trending_updated_epoch: cache.trending_updated_epoch,
                },
                Err(_) => Self::default(),
            },
            Err(_) => Self::default(),
        }
    }

    /// Serialize the current state to `recommendations_cache.json`.
    pub fn save(&self) {
        let cache = RecommendationCache {
            artist_scores: self.artist_scores.clone(),
            recent_played_keys: self.recent_played_keys.iter().cloned().collect(),
            skipped_keys: self.skipped_keys.clone(),
            cached_queries: self.cached_queries.clone(),
            cached_results: self.cached_results.clone(),
            last_updated_epoch: self.last_updated_epoch,
            trending_tracks: self.trending_tracks.clone(),
            trending_updated_epoch: self.trending_updated_epoch,
        };
        if let Ok(json) = serde_json::to_string_pretty(&cache) {
            let _ = std::fs::write(cache_path(), json);
        }
    }

    /// The user liked this track: strongly boost the artist.
    pub fn record_like(&mut self, artist: &str, key: &str) {
        self.bump(artist, LIKE_POINTS);
        self.mark_recent(key);
    }

    /// A track played to completion: moderate boost plus recency entry.
    pub fn record_complete_play(&mut self, artist: &str, key: &str) {
        self.bump(artist, COMPLETE_PLAY_POINTS);
        self.mark_recent(key);
    }

    /// A track was skipped early: penalize the artist and remember the key
    /// so the same video never resurfaces in the feed.
    pub fn record_early_skip(&mut self, artist: &str, key: &str) {
        self.bump(artist, EARLY_SKIP_POINTS);
        self.skipped_keys.insert(key.to_string());
    }

    /// Seed artist scores from the existing library at session start so a
    /// brand-new cache already reflects the user's taste. Liked artists
    /// count double; playlist artists get one point each per appearance.
    /// Placeholder names ("Unknown Artist", empty strings) are ignored, and
    /// playlist titles that look like artist names (e.g. "Charlie Puth",
    /// "Bee Gees") are seeded too — they're the strongest signal a user's
    /// library gives about who they actually listen to.
    pub fn seed_from_library(&mut self, liked_artists: &[String], playlist_artists: &[String]) {
        for artist in liked_artists {
            if !is_placeholder_artist(artist) {
                self.bump(artist, LIKE_POINTS);
            }
        }
        for artist in playlist_artists {
            if !is_placeholder_artist(artist) {
                self.bump(artist, 1);
            }
        }
    }

    /// Seed artist scores from playlist titles themselves (called in
    /// addition to [`Self::seed_from_library`]). Titles that are generic
    /// ("Mix", "Favorites", "Liked", single common words) are ignored;
    /// anything else is treated as an artist/collection the user curated.
    pub fn seed_from_playlist_names(&mut self, playlist_names: &[String]) {
        for name in playlist_names {
            let name = name.trim();
            if name.is_empty() || is_generic_playlist_name(name) {
                continue;
            }
            self.bump(name, 2);
        }
    }

    /// Store a batch of search queries and their raw results. The results
    /// arrive as one flattened batch (one group per query, concatenated by
    /// the fetcher in query order); the interleaving happens in the fetcher
    /// where the group boundaries are known. Kept verbatim after that;
    /// [`Self::filter_candidates`] prunes at read time so a changed taste
    /// profile (new skips/plays) applies to cached results too.
    pub fn cache_search_results(&mut self, queries: Vec<String>, results: Vec<SearchTrackResult>) {
        self.cached_queries = queries;
        self.cached_results = results;
        self.last_updated_epoch = now_epoch();
    }

    /// Cached raw results from the last query round, if any.
    pub fn cached_results(&self) -> &[SearchTrackResult] {
        &self.cached_results
    }

    /// Drop the persisted cached results (Refresh button forces a real
    /// network fetch instead of hydrating from stale entries).
    pub fn clear_cached_results(&mut self) {
        self.cached_results.clear();
        self.cached_queries.clear();
    }

    /// True when no artist has any score yet (fresh cache).
    pub fn artist_scores_empty(&self) -> bool {
        self.artist_scores.is_empty()
    }

    /// Build 2–4 YouTube search queries mixing the user's top artists with
    /// genre-similar discovery queries ("songs similar to X", "artists like
    /// X and Y") and era/genre guesses. `rotate` (Refresh button) shuffles
    /// the artist order first, so every refresh surfaces different seeds.
    pub fn build_search_queries(&self, rotate: bool) -> Vec<String> {
        if self.artist_scores.is_empty() {
            return Vec::new();
        }
        let mut artists: Vec<(&String, &i32)> = self.artist_scores.iter().collect();
        artists.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        // Refresh rotation: shuffle before taking the top N so each round
        // draws from different (still highly-scored) artists.
        if rotate && artists.len() > 2 {
            let mut rng = pseudo_rng(now_epoch());
            for i in (1..artists.len()).rev() {
                let j = (rng % (i as u64 + 1)) as usize;
                rng = pseudo_rng(rng);
                artists.swap(i, j);
            }
        }
        let top: Vec<&str> = artists
            .iter()
            .map(|(a, _)| a.trim())
            .filter(|a| !a.is_empty())
            .take(3)
            .collect();
        let mood = if is_after_nine_pm() { "chill" } else { "mix" };
        let mut queries = Vec::new();
        // Direct artist queries (mood-flavored).
        for artist in top.iter().take(2) {
            queries.push(format!("{artist} {mood}"));
        }
        // Similar-artist discovery queries.
        if let Some(first) = top.first() {
            queries.push(format!("songs similar to {first}"));
        }
        if top.len() >= 2 {
            queries.push(format!(
                "artists like {} and {}",
                top[0], top[1]
            ));
        }
        // Era/genre query derived from the artist names' dominant vibe.
        if let Some(query) = self.era_genre_query(&top) {
            queries.push(query);
        }
        // Fewer than two usable queries: pad with a generic mood query so
        // the feed still gets fresh material.
        if queries.len() < 2 {
            queries.push(format!("recommended songs {mood}"));
        }
        queries
    }

    /// Guess a "90s 2000s pop ballads" / "acoustic singer songwriter" style
    /// era-genre query from the seed artist names. Heuristic: look for era
    /// hints in the names themselves and fall back to a generic ballad/pop
    /// hits query that fits Sonora's audience.
    fn era_genre_query(&self, top_artists: &[&str]) -> Option<String> {
        let joined = top_artists.join(" ").to_lowercase();
        // Era hints inside artist/playlist names ("Bee Gees", "90s hits").
        let era = if joined.contains("90") || joined.contains("boyz") || joined.contains("westlife")
        {
            "90s 2000s"
        } else if joined.contains("2010") || joined.contains("2015") {
            "2010s"
        } else {
            "90s 2000s"
        };
        let genres = [
            format!("{era} pop ballads and vocal pop hits"),
            format!("{era} acoustic pop singer songwriter hits"),
            format!("{era} chart hits playlist"),
        ];
        // Deterministic rotation by day so the genre guess drifts over time.
        let pick = (now_epoch() / 86400) as usize % genres.len();
        Some(genres.into_iter().nth(pick).unwrap_or_default())
    }

    // ---------- Trending Now (chart hits, 6-hour TTL) ----------

    /// Queries for the Trending Now shelf: current chart hits, with a
    /// region-flavored variant.
    pub fn trending_queries() -> Vec<String> {
        let year = 2026;
        vec![
            format!("Top Hits {year}"),
            format!("Malaysia Top Pop Hits {year}"),
        ]
    }

    /// Cached trending tracks, if any.
    pub fn trending_tracks(&self) -> &[SearchTrackResult] {
        &self.trending_tracks
    }

    /// Seconds since trending was last written (u64::MAX when never).
    /// The in-session refresh cadence lives in app.rs; this helper is kept
    /// for tools/tests inspecting cache age.
    #[allow(dead_code)]
    pub fn trending_age_secs(&self) -> u64 {
        if self.trending_updated_epoch == 0 {
            u64::MAX
        } else {
            now_epoch().saturating_sub(self.trending_updated_epoch)
        }
    }

    /// True when the trending cache is populated and under 6 hours old.
    /// Governs hydration only; in-session refreshes bypass it.
    #[allow(dead_code)]
    pub fn trending_fresh(&self) -> bool {
        !self.trending_tracks.is_empty() && self.trending_age_secs() < 6 * 3600
    }

    /// Store a fresh batch of trending tracks (already filtered by the
    /// caller) and stamp the write time.
    pub fn set_trending_tracks(&mut self, tracks: Vec<SearchTrackResult>) {
        self.trending_tracks = tracks;
        self.trending_updated_epoch = now_epoch();
    }

    /// Filter raw trending search hits: drop full-album compilations
    /// (longer than 10 minutes), deduplicate by video ID and title, keep at
    /// most 2 tracks per artist (case-insensitive), cap at 10.
    pub fn filter_trending(&self, raw: Vec<SearchTrackResult>) -> Vec<SearchTrackResult> {
        const TRENDING_CAP: usize = 10;
        const MAX_PER_ARTIST: usize = 2;
        const ALBUM_COMPILATION_SECS: u32 = 10 * 60;
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut seen_titles: HashSet<String> = HashSet::new();
        let mut per_artist: HashMap<String, usize> = HashMap::new();
        let mut out = Vec::with_capacity(TRENDING_CAP);
        for track in raw {
            if out.len() >= TRENDING_CAP {
                break;
            }
            // Full-album compilations / mixtapes are useless on a shelf.
            if track.duration_secs > ALBUM_COMPILATION_SECS {
                continue;
            }
            if !seen_ids.insert(track.id.clone()) {
                continue;
            }
            if !seen_titles.insert(track.title.clone()) {
                continue;
            }
            let artist_key = normalize_artist(&track.channel);
            let count = per_artist.entry(artist_key).or_insert(0);
            if *count >= MAX_PER_ARTIST {
                continue;
            }
            *count += 1;
            out.push(track);
        }
        out
    }

    /// Remove candidates that were skipped or played recently, exclude long
    /// mixes/compilations (known duration over 10 minutes), enforce a
    /// maximum of 2 tracks per artist (case-insensitive), deduplicate by
    /// video ID and title, and cap the list at 10 tracks. When strict
    /// filtering would leave fewer than 6 tracks, the skip/recency filters
    /// are relaxed (dedup + per-artist caps still apply) so a small result
    /// set is never wiped out completely.
    pub fn filter_candidates(&self, raw: Vec<SearchTrackResult>) -> Vec<SearchTrackResult> {
        let mut out = self.filter_strict(raw.iter().cloned());
        if out.len() < 6 {
            // Relax: re-run keeping only the dedup + diversity rules.
            let mut relaxed = self.filter_dedup_only(raw.iter().cloned());
            relaxed.truncate(CANDIDATE_CAP);
            out = relaxed;
        }
        out
    }

    /// Tracks with a known duration longer than 10 minutes are megamixes /
    /// full-album uploads — useless on a per-song shelf. Zero/unknown
    /// durations pass (they're healed to real values on play).
    fn is_long_mix(track: &SearchTrackResult) -> bool {
        track.duration_secs > 0 && track.duration_secs > 600
    }

    /// Strict pass: skip-list + recency + dedup + per-artist cap.
    fn filter_strict(&self, raw: impl Iterator<Item = SearchTrackResult>) -> Vec<SearchTrackResult> {
        self.filter_with(raw, |this, id| {
            this.skipped_keys.contains(id) || this.recent_contains(id)
        })
    }

    /// Relaxed pass: dedup + per-artist cap only.
    fn filter_dedup_only(
        &self,
        raw: impl Iterator<Item = SearchTrackResult>,
    ) -> Vec<SearchTrackResult> {
        self.filter_with(raw, |_, _| false)
    }

    /// Shared filter core: `exclude` decides skip/recency exclusion; dedup
    /// by video ID/title, the per-artist diversity cap, and the 10-track
    /// cap always apply.
    fn filter_with(
        &self,
        raw: impl Iterator<Item = SearchTrackResult>,
        exclude: impl Fn(&Self, &str) -> bool,
    ) -> Vec<SearchTrackResult> {
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut seen_titles: HashSet<String> = HashSet::new();
        let mut per_artist: HashMap<String, usize> = HashMap::new();
        let mut out = Vec::with_capacity(CANDIDATE_CAP);
        for track in raw {
            if out.len() >= CANDIDATE_CAP {
                break;
            }
            // Long mixes (45-minute megamixes, full-album uploads) never
            // belong on a per-song shelf.
            if Self::is_long_mix(&track) {
                continue;
            }
            if exclude(self, &track.id) {
                continue;
            }
            if !seen_ids.insert(track.id.clone()) {
                continue;
            }
            if !seen_titles.insert(track.title.clone()) {
                continue;
            }
            let artist_key = normalize_artist(&track.channel);
            let count = per_artist.entry(artist_key).or_insert(0);
            if *count >= MAX_TRACKS_PER_ARTIST {
                continue;
            }
            *count += 1;
            out.push(track);
        }
        out
    }

    fn recent_contains(&self, key: &str) -> bool {
        self.recent_played_keys.iter().any(|k| k == key)
    }

    fn mark_recent(&mut self, key: &str) {
        if key.is_empty() || self.recent_played_keys.iter().any(|k| k == key) {
            return;
        }
        self.recent_played_keys.push_back(key.to_string());
        while self.recent_played_keys.len() > RECENT_PLAYED_CAP {
            self.recent_played_keys.pop_front();
        }
    }

    fn bump(&mut self, artist: &str, delta: i32) {
        let artist = artist.trim();
        if artist.is_empty() {
            return;
        }
        let score = self.artist_scores.entry(artist.to_string()).or_insert(0);
        *score += delta;
    }
}

/// Case-insensitive artist key for diversity caps. Strips common channel
/// suffixes ("- Topic", "VEVO", "Official") so "Westlife - Topic" and
/// "Westlife" count as the same artist.
fn normalize_artist(artist: &str) -> String {
    let mut a = artist.trim().to_lowercase();
    for suffix in [" - topic", "vevo", "official", "official channel"] {
        if a.ends_with(suffix) {
            a.truncate(a.len() - suffix.len());
            break;
        }
    }
    a.trim().trim_end_matches(['-', ' ']).trim().to_string()
}

/// Tiny xorshift-style PRNG seeded from a u64 — enough for query rotation
/// without pulling in a rand crate.
fn pseudo_rng(seed: u64) -> u64 {
    let mut s = seed | 1;
    s ^= s << 13;
    s ^= s >> 7;
    s ^= s << 17;
    s
}

/// Placeholder artist names that carry no taste signal (missing ID3 tags,
/// placeholder YouTube channels).
fn is_placeholder_artist(artist: &str) -> bool {
    let a = artist.trim().to_lowercase();
    a.is_empty() || a == "unknown artist" || a == "unknown" || a == "various artists"
}

/// Generic playlist titles that are NOT artist names and must not become
/// search seeds.
fn is_generic_playlist_name(name: &str) -> bool {
    const GENERIC: &[&str] = &[
        "mix", "playlist", "favorites", "favourites", "liked", "liked songs", "music",
        "songs", "my songs", "temp", "downloads", "new playlist", "favorites songs",
    ];
    let n = name.trim().to_lowercase();
    GENERIC.contains(&n.as_str())
}

/// Same data directory convention as `persist.rs`: `%APPDATA%\Sonora` when
/// available, otherwise the current directory.
fn data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("SONORA_DATA_DIR") {
        if !dir.is_empty() {
            let path = PathBuf::from(&dir);
            let _ = std::fs::create_dir_all(&path);
            return path;
        }
    }
    match std::env::var("APPDATA") {
        Ok(appdata) if !appdata.is_empty() => {
            let dir = PathBuf::from(appdata).join("Sonora");
            let _ = std::fs::create_dir_all(&dir);
            dir
        }
        _ => PathBuf::from("."),
    }
}

fn cache_path() -> PathBuf {
    data_dir().join(CACHE_FILE_NAME)
}

fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Local hour >= 21 (9 PM) means a calmer mood suffix. Uses the local
/// timezone via `libc`-free `std` only: read `TZ` offset is not available,
/// so fall back to UTC hour which is close enough for a mood heuristic.
fn is_after_nine_pm() -> bool {
    // `std` cannot give local time portably; UTC is a fine heuristic here.
    let secs = now_epoch();
    let hour_utc = (secs / 3600) % 24;
    hour_utc >= 21
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scores_and_recency_track_events() {
        let mut engine = RecommendationEngine::default();
        engine.record_like("A", "k1");
        engine.record_complete_play("A", "k2");
        engine.record_early_skip("B", "k3");
        assert_eq!(engine.artist_scores["A"], LIKE_POINTS + COMPLETE_PLAY_POINTS);
        assert_eq!(engine.artist_scores["B"], EARLY_SKIP_POINTS);
        assert!(engine.recent_contains("k1"));
        assert!(engine.skipped_keys.contains("k3"));
    }

    #[test]
    fn recent_played_keys_cap_at_100() {
        let mut engine = RecommendationEngine::default();
        for i in 0..120 {
            engine.record_complete_play("A", &format!("k{i}"));
        }
        assert_eq!(engine.recent_played_keys.len(), RECENT_PLAYED_CAP);
        assert!(!engine.recent_contains("k0"));
        assert!(engine.recent_contains("k119"));
    }

    #[test]
    fn filter_removes_skipped_recent_and_duplicates() {
        let mut engine = RecommendationEngine::default();
        engine.record_early_skip("B", "skip");
        engine.record_complete_play("A", "played");
        let track = |id: &str, title: &str| OnlineTrack {
            id: id.to_string(),
            title: title.to_string(),
            channel: String::new(),
            raw_channel: String::new(),
            duration_secs: 0,
            thumbnail_url: None,
        };
        let raw = vec![
            track("skip", "Skipped"),
            track("played", "Played"),
            track("dup", "Same"),
            track("dup", "Same"),
            track("fresh", "Fresh"),
        ];
        let out = engine.filter_candidates(raw);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].id, "dup");
        assert_eq!(out[1].id, "fresh");
    }

    #[test]
    fn queries_come_from_top_artists_with_discovery() {
        let mut engine = RecommendationEngine::default();
        engine.record_like("Alpha", "a");
        engine.record_like("Beta", "b");
        engine.record_like("Gamma", "c");
        let queries = engine.build_search_queries(false);
        assert!(queries.len() >= 2);
        // Direct mood query for the top artist plus a similar-artist query.
        assert!(queries[0].starts_with("Alpha"));
        assert!(queries.iter().any(|q| q.contains("songs similar to")));
        assert!(queries
            .iter()
            .any(|q| q.contains("artists like Alpha and Beta")));
        // Rotation still produces valid queries from the same pool.
        let rotated = engine.build_search_queries(true);
        assert!(rotated.iter().any(|q| q.contains("songs similar to")));
    }

    #[test]
    fn per_artist_cap_enforced() {
        let engine = RecommendationEngine::default();
        let track = |id: &str, channel: &str| OnlineTrack {
            id: id.to_string(),
            title: id.to_string(),
            channel: channel.to_string(),
            raw_channel: String::new(),
            duration_secs: 0,
            thumbnail_url: None,
        };
        let raw = vec![
            track("a1", "Westlife - Topic"),
            track("a2", "westlife"),
            track("a3", "WESTLIFE - Topic"), // 3rd: must be dropped
            track("b1", "Bee Gees"),
        ];
        let out = engine.filter_candidates(raw);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].id, "a1");
        assert_eq!(out[1].id, "a2");
        assert_eq!(out[2].id, "b1");
    }

    #[test]
    fn trending_filters_albums_and_caps_artists() {
        let engine = RecommendationEngine::default();
        let track = |id: &str, channel: &str, secs: u32| OnlineTrack {
            id: id.to_string(),
            title: id.to_string(),
            channel: channel.to_string(),
            raw_channel: String::new(),
            duration_secs: secs,
            thumbnail_url: None,
        };
        let raw = vec![
            track("album", "X", 11 * 60), // compilation: dropped
            track("t1", "A", 200),
            track("t2", "a - topic", 200),
            track("t3", "A", 200), // 3rd for A: dropped
            track("t4", "B", 200),
        ];
        let out = engine.filter_trending(raw);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].id, "t1");
        assert_eq!(out[1].id, "t2");
        assert_eq!(out[2].id, "t4");
    }
}
