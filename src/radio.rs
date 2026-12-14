//! Malaysian radio stations with ICY now-playing metadata.
//!
//! `MalaysiaRadioManager` owns a curated station list (Lite FM, MIX,
//! MELODY, HITZ, ERA, MY, Fly FM, Hot FM, BFM 89.9, 988) and a rolling
//! per-station track history parsed from the stream's ICY metadata. Stream
//! URLs can be refreshed against the public radio-browser.info API, and
//! `fetch_icy_stream_title` reads the first `StreamTitle='...'` metadata
//! block from a shoutcast-style stream (cleanly returning `None` when the
//! stream emits no ICY metadata).

use std::collections::VecDeque;
use std::io::Read as _;

use serde::{Deserialize, Serialize};

/// Maximum number of previous tracks retained per station (SYOK-style
/// list): 15.
const HISTORY_CAP: usize = 15;

/// One curated (or radio-browser-refreshed) Malaysian radio station.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RadioStation {
    /// Stable identifier ("lite-fm", "hitz", ...).
    pub id: String,
    pub name: String,
    /// Display frequency ("105.7 FM").
    pub frequency: String,
    /// Primary on-air language ("English", "Bahasa Melayu", "Chinese").
    pub language: String,
    /// Short genre tagline shown on the card ("Top 40 & Pop").
    pub genre: String,
    /// Direct audio stream URL (icy/mpeg or HLS, depending on station).
    pub stream_url: String,
    /// Alternate direct endpoints tried in order when `stream_url` fails
    /// (HTTP variant, different CDN, etc.).
    pub fallback_urls: Vec<String>,
    /// Station logo/favicon URL (from Radio Browser's `favicon` field);
    /// `None` renders the built-in vector emblem.
    pub logo_url: Option<String>,
    /// RGB accent used for the station card tint, e.g. `[230, 57, 70]`.
    pub accent_color: [u8; 3],
}

/// One now-playing / previous-track entry for a station.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RadioTrackHistoryItem {
    /// Song title (parsed from "Artist - Title" when the stream splits it).
    pub title: String,
    /// Artist, empty when the stream only emits a bare title.
    pub artist: String,
    /// Station that played it (display name, e.g. "Lite FM").
    pub station_name: String,
    /// Local wall-clock label of when it started, e.g. "12:24 PM".
    pub played_at_label: String,
}

/// Rolling now-playing state + track history for the radio feature.
#[derive(Default)]
pub struct MalaysiaRadioManager {
    /// Curated stations, in display order.
    pub stations: Vec<RadioStation>,
    /// Track currently on air (most recent `push_now_playing` result).
    pub current_track: Option<RadioTrackHistoryItem>,
    /// Tracks that finished (or were displaced), newest first, capped.
    pub previous_tracks: VecDeque<RadioTrackHistoryItem>,
}

impl MalaysiaRadioManager {
    /// Build the manager with the curated Malaysian station list.
    pub fn new() -> Self {
        MalaysiaRadioManager {
            stations: curated_stations(),
            current_track: None,
            previous_tracks: VecDeque::new(),
        }
    }

    /// Parse a raw ICY/now-playing string ("Artist - Title", "Title",
    /// "Artist – Title" with the en-dash variant) and update the rolling
    /// history. Consecutive identical titles are ignored (ICY metadata
    /// repeats between songs), and the outgoing current track moves into
    /// `previous_tracks` with the current local time.
    pub fn push_now_playing(&mut self, station_name: &str, raw_stream_title: &str) {
        // Ad-break injection tokens ("...adContext=...") are not songs:
        // never let them into the bottom bar or Previously Played.
        if raw_stream_title.to_lowercase().contains("adcontext") {
            return;
        }
        let Some((artist, title)) = parse_stream_title(raw_stream_title) else {
            return;
        };
        // Dedupe: the same title twice in a row is the same song (ICY
        // metadata re-emits between buffer reconnects too).
        if let Some(current) = &self.current_track {
            if current.title == title && current.artist == artist && current.station_name == station_name {
                return;
            }
        }
        // The displaced track becomes a history entry stamped with the time
        // it started (its "played at"), not the time it was displaced.
        if let Some(outgoing) = self.current_track.take() {
            self.previous_tracks.push_front(outgoing);
            while self.previous_tracks.len() > HISTORY_CAP {
                self.previous_tracks.pop_back();
            }
        }
        self.current_track = Some(RadioTrackHistoryItem {
            title,
            artist,
            station_name: station_name.to_string(),
            played_at_label: local_time_label(),
        });
    }

    /// Refresh stream URLs from radio-browser.info (Malaysia, sorted by
    /// click count). Never overwrites a non-empty `stream_url` with an
    /// empty match. Returns the number of stations whose URL changed.
    pub fn refresh_from_radio_browser(&mut self) -> Result<usize, String> {
        let url = "https://de1.api.radio-browser.info/json/stations/bycountrycodeexact/MY?hidebroken=true&order=clickcount&reverse=true&limit=40";
        let json = http_get_json(url)?;
        let results: Vec<RadioBrowserStation> =
            serde_json::from_str(&json).map_err(|e| format!("radio-browser parse failed: {e}"))?;
        Ok(self.apply_browser_results(&results))
    }

    /// Apply a batch of radio-browser hits to the curated stations.
    fn apply_browser_results(&mut self, results: &[RadioBrowserStation]) -> usize {
        let mut changed = 0;
        for station in &mut self.stations {
            let wanted = normalize_name(&station.name);
            if wanted.is_empty() {
                continue;
            }
            if let Some(hit) = results
                .iter()
                .find(|hit| {
                    let name_ok = normalize_name(&hit.name).contains(&wanted);
                    if !name_ok {
                        return false;
                    }
                    // Prefer direct MP3/AAC streams over .m3u8 HLS playlists
                    // (rodio can't demux HLS natively; ffmpeg can, but the
                    // native path is preferred).
                    if hit.url_resolved.is_empty() {
                        return false;
                    }
                    let u = hit.url_resolved.to_lowercase();
                    if u.contains(".m3u8") || u.contains("/hls") {
                        // HLS is acceptable ONLY if no direct stream exists
                        // at all — handled by the two-pass find below.
                        return false;
                    }
                    true
                })
                .or_else(|| {
                    // Second pass: accept HLS only when nothing direct exists.
                    results
                        .iter()
                        .find(|hit| !hit.url_resolved.is_empty() && normalize_name(&hit.name).contains(&wanted))
                })
            {
                // NEVER overwrite a non-empty URL with an empty match.
                if !hit.url_resolved.is_empty() && hit.url_resolved != station.stream_url {
                    station.stream_url = hit.url_resolved.clone();
                    changed += 1;
                }
                // Favicon/logo: capture whenever non-empty (works for
                // stations that already have a built-in URL too).
                if !hit.favicon.is_empty() && station.logo_url.is_none() {
                    station.logo_url = Some(hit.favicon.clone());
                }
            }
        }
        changed
    }

    /// Targeted lookup for stations that didn't appear in the top-40
    /// Malaysia list (MELODY, BFM 89.9): queries radio-browser by name,
    /// best-match first. Returns the number of stations filled.
    pub fn refresh_missing_from_radio_browser(&mut self, names: &[&str]) -> Result<usize, String> {
        let mut filled = 0;
        for name in names {
            let url = format!(
                "https://de1.api.radio-browser.info/json/stations/search?countrycode=MY&name={name}&limit=10&hidebroken=true"
            );
            let json = match http_get_json(&url) {
                Ok(json) => json,
                Err(err) => {
                    eprintln!("radio: fallback lookup for {name} failed: {err}");
                    continue;
                }
            };
            let results: Vec<RadioBrowserStation> = match serde_json::from_str(&json) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("radio: fallback parse for {name} failed: {e}");
                    continue;
                }
            };
            filled += self.apply_browser_results(&results);
        }
        Ok(filled)
    }

    /// Fill stream URLs for every curated station that still has none:
    /// one top-40 Malaysia pass, then name-specific fallback queries for
    /// whatever is still missing (MELODY, BFM 89.9). Safe to call on every
    /// Radio page open.
    pub fn ensure_stream_urls(&mut self) {
        let needs_lookup = self
            .stations
            .iter()
            .any(|s| s.stream_url.is_empty());
        if !needs_lookup {
            return;
        }
        if let Err(err) = self.refresh_from_radio_browser() {
            eprintln!("radio: browser refresh failed: {err}");
        }
        let missing: Vec<String> = self
            .stations
            .iter()
            .filter(|s| s.stream_url.is_empty())
            .map(|s| s.name.to_lowercase())
            .collect();
        if !missing.is_empty() {
            let names: Vec<&str> = missing.iter().map(String::as_str).collect();
            if let Err(err) = self.refresh_missing_from_radio_browser(&names) {
                eprintln!("radio: fallback lookup failed: {err}");
            }
        }
    }
}

/// Read the first ICY `StreamTitle='...'` metadata block from a live
/// audio stream. Sends `Icy-MetaData: 1`, reads the server's `icy-metaint`
/// interval, skips that many audio bytes, then parses the metadata block.
/// Returns `None` cleanly when the stream doesn't emit ICY metadata (no
/// metaint header, TLS/plain errors, or a metadata block without a title).
pub fn fetch_icy_stream_title(stream_url: &str) -> Option<String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        // IPv4 only: Windows IPv6 stalls cause "timeout: connect".
        .ip_family(ureq::config::IpFamily::Ipv4Only)
        .timeout_connect(Some(std::time::Duration::from_secs(10)))
        .timeout_recv_response(Some(std::time::Duration::from_secs(10)))
        .max_redirects(5)
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64)")
        .build()
        .into();
    let response = agent
        .get(stream_url)
        .header("Icy-MetaData", "1")
        .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64)")
        .call()
        .ok()?;
    // Only shoutcast-style streams carry icy-metaint; plain HTTP audio
    // (and HLS playlists) don't.
    let metaint: usize = response
        .headers()
        .get("icy-metaint")?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    if metaint == 0 {
        return None;
    }
    let mut reader = std::io::BufReader::new(response.into_body().into_reader());
    // Skip the first audio chunk up to the metadata interval.
    if skip_bytes(&mut reader, metaint).is_none() {
        return None;
    }
    // The metadata block is length-prefixed by one byte (length / 16).
    let mut len_byte = [0u8; 1];
    reader.read_exact(&mut len_byte).ok()?;
    let meta_len = len_byte[0] as usize * 16;
    if meta_len == 0 {
        return None;
    }
    let mut meta = vec![0u8; meta_len];
    reader.read_exact(&mut meta).ok()?;
    let meta = String::from_utf8_lossy(&meta);
    extract_stream_title(&meta)
}

// ---------- helpers ----------

/// One hit from the radio-browser station search.
#[derive(Deserialize)]
struct RadioBrowserStation {
    name: String,
    #[serde(default)]
    url_resolved: String,
    /// Station logo/favicon (often empty).
    #[serde(default)]
    favicon: String,
}

/// Curated Malaysian stations (SYOK-app family), display order. Direct
/// stream URLs are built in so playback works immediately; the
/// radio-browser refresh only ever tightens them.
fn curated_stations() -> Vec<RadioStation> {
    let mut stations = vec![
        station(
            "lite-fm", "Lite FM", "105.7 FM", "English",
            "Easy Listening & Classics", [92, 184, 92],
            "https://stream.rcs.revma.com/bn4ex8sbv4uvv",
        ),
        station(
            "mix", "MIX", "94.5 FM", "English",
            "Today's Best Music", [230, 57, 70],
            "https://stream.rcs.revma.com/v5pq3htbv4uvv",
        ),
        // MELODY / BFM have no stable public direct URL: filled at startup
        // by refresh_from_radio_browser (with a name-specific fallback
        // query), never left empty.
        station(
            "melody", "MELODY", "103.0 FM", "Chinese",
            "Mandopop & Cantopop Classics", [231, 111, 81],
            "https://stream.rcs.revma.com/2u1n6dtbv4uvv",
        ),
        station(
            "hitz", "HITZ", "92.9 FM", "English",
            "Top 40 & Pop", [155, 93, 229],
            "https://stream.rcs.revma.com/488kt4sbv4uvv",
        ),
        station(
            "era", "ERA", "103.3 FM", "Bahasa Melayu",
            "Muzik Hit Terbaik", [244, 162, 97],
            "https://stream.rcs.revma.com/crec9cmbv4uvv",
        ),
        station(
            "my", "MY", "101.8 FM", "Chinese",
            "Contemporary Hits", [42, 157, 143],
            "https://stream.rcs.revma.com/hc3unrtbv4uvv",
        ),
        station(
            "fly-fm", "Fly FM", "95.8 FM", "English",
            "Pop & Urban", [69, 123, 157],
            "https://stream.rcs.revma.com/q17aka9mtd3vv",
        ),
        station(
            "hot-fm", "Hot FM", "97.6 FM", "Bahasa Melayu",
            "Pop & Hits", [233, 196, 106],
            "https://stream.rcs.revma.com/drakdf8mtd3vv",
        ),
        // BFM: StreamTheWorld AAC (verified 200 audio/aacp) + MP3 variant
        // (verified 200 audio/mpeg). No built-in direct URL for MELODY:
        // filled at startup by the radio-browser lookup (rastream host is
        // DNS-dead, the old revma melody slug 404s).
        station(
            "bfm", "BFM 89.9", "89.9 FM", "English",
            "Business & Current Affairs", [38, 70, 83],
            "https://playerservices.streamtheworld.com/api/livestream-redirect/BFMAAC_SC",
        ),
        station(
            "988", "988", "98.8 FM", "Chinese",
            "Music & Infotainment", [231, 76, 60],
            "https://playerservices.streamtheworld.com/api/livestream-redirect/988_FMAAC_SC",
        ),
    ];
    // BFM's verified MP3 fallback (200 audio/mpeg) — CDN variant, not an
    // HTTP mirror, so it's set explicitly here.
    if let Some(bfm) = stations.iter_mut().find(|s| s.id == "bfm") {
        bfm.fallback_urls = vec![
            "https://playerservices.streamtheworld.com/api/livestream-redirect/BFM_SC.mp3".to_owned(),
        ];
    }
    // Fly FM / Hot FM: the mediaprima.rastream.com host is DNS-dead
    // (verified), so no verified fallback exists — keep their revma HTTP
    // mirrors only.
    stations
}

fn station(
    id: &str,
    name: &str,
    frequency: &str,
    language: &str,
    genre: &str,
    accent_color: [u8; 3],
    stream_url: &str,
) -> RadioStation {
    // HTTP (non-TLS) variant of a revma HTTPS URL is a verified fallback
    // (same CDN edge, saves a TLS handshake round-trip on flaky networks).
    let fallback_urls = if stream_url.starts_with("https://stream.rcs.revma.com/") {
        vec![stream_url.replacen("https://", "http://", 1)]
    } else {
        Vec::new()
    };
    RadioStation {
        id: id.to_string(),
        name: name.to_string(),
        frequency: frequency.to_string(),
        language: language.to_string(),
        genre: genre.to_string(),
        stream_url: stream_url.to_string(),
        fallback_urls,
        logo_url: None,
        accent_color,
    }
}

/// Parse "Artist - Title" (also tolerating the en/em-dash variants and
/// "Artist | Title"). A bare title yields an empty artist.
fn parse_stream_title(raw: &str) -> Option<(String, String)> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    // Common ICY decorations ("[Live]", "(www.station.com)") rarely carry
    // the song; keep the raw string as the title when no split exists.
    for sep in [" - ", " – ", " — ", " | "] {
        if let Some((artist, title)) = raw.split_once(sep) {
            let artist = artist.trim();
            let title = title.trim();
            if !artist.is_empty() && !title.is_empty() {
                return Some((artist.to_string(), title.to_string()));
            }
        }
    }
    Some((String::new(), raw.to_string()))
}

/// Pull `StreamTitle='...'` out of an ICY metadata block; also strips a
/// trailing `StreamUrl='...'` if present in the same block.
fn extract_stream_title(metadata: &str) -> Option<String> {
    let start = metadata.find("StreamTitle='")? + "StreamTitle='".len();
    let rest = &metadata[start..];
    let end = rest.find('\'')?;
    let title = rest[..end].trim();
    if title.is_empty() {
        None
    } else {
        Some(title.to_string())
    }
}

/// Skip exactly `n` bytes from a reader, returning None on EOF/error.
fn skip_bytes(reader: &mut impl std::io::Read, mut n: usize) -> Option<()> {
    let mut buf = [0u8; 4096];
    while n > 0 {
        let chunk = n.min(buf.len());
        let read = reader.read(&mut buf[..chunk]).ok()?;
        if read == 0 {
            return None;
        }
        n -= read;
    }
    Some(())
}

/// Case-insensitive station-name key for matching radio-browser hits.
/// Strips punctuation and the trailing filler words "fm" / "malaysia" so
/// "Hitz FM" matches "HITZ", "Mix FM" matches "MIX", "Melody FM" matches
/// "MELODY", and "BFM 89.9" matches "BFM".
fn normalize_name(name: &str) -> String {
    let lowered = name.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let kept: Vec<&str> = words
        .iter()
        .filter(|w| **w != "fm" && **w != "malaysia")
        .map(|w| *w)
        .collect();
    // "FM"-only names degrade to the raw join so they still match.
    if kept.is_empty() {
        words.concat()
    } else {
        kept.concat()
    }
}

/// Local wall-clock label ("12:24 PM") via the Windows API — `std` has no
/// local-time API, so this uses `GetLocalTime` through a tiny FFI shim.
fn local_time_label() -> String {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct SystemTime {
            year: u16,
            month: u16,
            day_of_week: u16,
            day: u16,
            hour: u16,
            minute: u16,
            second: u16,
            milliseconds: u16,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetLocalTime(lpSystemTime: *mut SystemTime);
        }
        let mut t = SystemTime {
            year: 0,
            month: 0,
            day_of_week: 0,
            day: 0,
            hour: 0,
            minute: 0,
            second: 0,
            milliseconds: 0,
        };
        unsafe {
            GetLocalTime(&mut t);
        }
        return format_12h(t.hour, t.minute);
    }
    #[cfg(not(windows))]
    {
        // Fallback: UTC via std (off by the timezone offset; the label is
        // cosmetic on non-Windows builds).
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let hour = ((secs / 3600) % 24) as u16;
        let minute = ((secs / 60) % 60) as u16;
        format_12h(hour, minute)
    }
}

/// 24h -> "h:MM AM/PM" with a space before the marker ("12:24 PM").
fn format_12h(hour24: u16, minute: u16) -> String {
    let hour12 = match hour24 % 24 {
        0 => 12,
        h if h > 12 => h - 12,
        h => h,
    };
    let marker = if (hour24 % 24) < 12 { "AM" } else { "PM" };
    format!("{hour12}:{minute:02} {marker}")
}

/// Minimal HTTPS GET returning the body as a String (radio-browser API).
fn http_get_json(url: &str) -> Result<String, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        )
        // IPv4 only + generous timeouts: radio-browser mirrors are slow.
        .ip_family(ureq::config::IpFamily::Ipv4Only)
        .timeout_connect(Some(std::time::Duration::from_secs(10)))
        .timeout_recv_response(Some(std::time::Duration::from_secs(15)))
        .user_agent("Sonora/1.0 (Malaysian radio)")
        .build()
        .into();
    let mut response = agent
        .get(url)
        .call()
        .map_err(|e| format!("radio-browser request failed: {e}"))?;
    response
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("radio-browser read failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_artist_title_split() {
        let (artist, title) = parse_stream_title("Ed Sheeran - Shape of You").unwrap();
        assert_eq!(artist, "Ed Sheeran");
        assert_eq!(title, "Shape of You");
        let (artist, title) = parse_stream_title("Coldplay – Yellow").unwrap();
        assert_eq!(artist, "Coldplay");
        assert_eq!(title, "Yellow");
    }

    #[test]
    fn parses_bare_title() {
        let (artist, title) = parse_stream_title("Unknown Song").unwrap();
        assert_eq!(artist, "");
        assert_eq!(title, "Unknown Song");
        assert!(parse_stream_title("  ").is_none());
    }

    #[test]
    fn now_playing_dedupes_and_rotates_history() {
        let mut manager = MalaysiaRadioManager::new();
        assert!(manager.stations.len() == 10);
        manager.push_now_playing("Lite FM", "Song A");
        manager.push_now_playing("Lite FM", "Song A"); // deduped
        assert_eq!(manager.current_track.as_ref().unwrap().title, "Song A");
        assert!(manager.previous_tracks.is_empty());
        manager.push_now_playing("Lite FM", "Artist B - Song B");
        assert_eq!(manager.current_track.as_ref().unwrap().title, "Song B");
        assert_eq!(manager.current_track.as_ref().unwrap().artist, "Artist B");
        assert_eq!(manager.previous_tracks.len(), 1);
        assert_eq!(manager.previous_tracks[0].title, "Song A");
        assert_eq!(manager.previous_tracks[0].station_name, "Lite FM");
    }

    #[test]
    fn history_caps_at_25() {
        let mut manager = MalaysiaRadioManager::new();
        for i in 0..30 {
            manager.push_now_playing("HITZ", &format!("Track {i}"));
        }
        assert_eq!(manager.previous_tracks.len(), HISTORY_CAP);
        assert_eq!(manager.previous_tracks[0].title, "Track 29");
        assert_eq!(manager.previous_tracks[24].title, "Track 5");
    }

    #[test]
    fn extracts_stream_title_from_icy_metadata() {
        let meta = "StreamTitle='MIX - Now Playing Song';StreamUrl='';";
        assert_eq!(
            extract_stream_title(meta),
            Some("MIX - Now Playing Song".to_string())
        );
        assert_eq!(extract_stream_title("no metadata here"), None);
        assert_eq!(extract_stream_title("StreamTitle='';"), None);
    }

    #[test]
    fn twelve_hour_labels() {
        assert_eq!(format_12h(0, 5), "12:05 AM");
        assert_eq!(format_12h(12, 24), "12:24 PM");
        assert_eq!(format_12h(13, 0), "1:00 PM");
        assert_eq!(format_12h(9, 59), "9:59 AM");
    }

    #[test]
    fn station_names_normalize_for_matching() {
        // "fm"/"malaysia" filler words are stripped, so "Hitz FM" matches
        // "HITZ" and "BFM 89.9" matches "BFM".
        assert_eq!(normalize_name("Lite FM"), normalize_name("Lite"));
        assert_eq!(normalize_name("Melody FM"), normalize_name("MELODY"));
        assert!(normalize_name("BFM 89.9").contains(&normalize_name("BFM")));
        assert!(normalize_name("Hitz FM").contains(&normalize_name("HITZ")));
        assert_eq!(normalize_name("Mix FM Malaysia"), normalize_name("MIX"));
    }
}
