# rustify-player — Progress

A lightweight, low-RAM, low-storage Windows desktop music player inspired by
Spotify's layout. Pure Rust only: no external binaries, WebView2, FFmpeg, or
database servers.

## Project status: UI shell complete (checkpoint)

### Tech foundation

- `eframe`/`egui` 0.33 with `default-features = false` and only
  `["glow", "default_fonts"]` — the `glow` renderer keeps compile times and
  binary size minimal; no `wgpu`.
- Size-oriented cargo profiles: `[profile.dev] debug = false`;
  `[profile.release] opt-level = "z"`, `lto = true`, `strip = "symbols"`,
  `codegen-units = 1`.
- GNU toolchain (`x86_64-pc-windows-gnu`); MinGW binutils (`dlltool`, `as`
  from `C:\msys64\ucrt64\bin`) required on PATH for `raw-dylib` crates
  (`windows-sys`, `libloading`, `parking_lot_core`).

### UI shell architecture (`src/`)

| Module        | Responsibility |
|---------------|----------------|
| `main.rs`     | Entry point; window creation (1100×720); installs the custom style via `PlayerApp::configure_style(&cc.egui_ctx)` |
| `app.rs`      | All UI: three-panel layout, custom-drawn widgets, page content, transport bar |
| `audio.rs`    | Transport state machine (`play`/`pause`/`stop`/`seek`, wall-clock position tracking, volume + mute) — no real audio output yet |
| `library.rs`  | `Track`/`Playlist` data model with 6 placeholder tracks, 2 playlists, timed placeholder lyrics |
| `sources.rs`  | Music source model (placeholder demo library + local folder entries) |

Layout: pure-black left sidebar (Home/Tracks/Sources with green active
indicators, "Your Library" with playlist cards and `+` to create), `#121212`
main panel with a top header (nav chevrons, live-filtering pill search), and a
warm `#1E242B` synced lyrics panel on the right (open by default, active line
in large bold white). Bottom 84px transport bar in three zones (30/40/30):
now-playing with heart toggle; centered shuffle/prev/play-pause/next/repeat
above a 4px pill seek bar with timestamps; lyrics toggle, mute speaker, and
matching pill volume bar.

Every widget is hand-painted (vertex-gradient meshes, circles, text) — no
stock egui widgets visible and no default blue anywhere. Album art is a
deterministic dual-tone gradient square with a title-derived monogram ("Neon
Corridor" → "NC"), so the UI is rich and colorful with zero image files.

### Theme polish applied

- Full `Visuals` override: sidebar `#000000`, content `#121212`, cards
  `#181818`/hover `#282828`, accent Spotify green `#1DB954`, text
  `#FFFFFF`/`#B3B3B3`; typography hierarchy (26/24/15/14/12.5).
- `18px` inner margins on all panels so headings never touch edges; `12px`
  quick-pick grid gap; `16px` section spacing.
- Idle transport bar shows a muted 48×48 `#181818` music-note placeholder with
  "Ready to play / Select any track", aligned with the active layout.
- Play triangle ~15px tall, nudged 1.5px right for optical centering in the
  white 40px circle; seek bar 6px below the button row.
- Seek and volume bars share one pill-bar painter: 4px track, white fill that
  turns `#1DB954` on hover, always-visible 10px circular thumb (green on
  hover). Speaker icon click toggles mute (shows 🔇); moving the volume bar
  unmutes.
- Space bar toggles play/pause; live search filters Home/Tracks by
  title/artist/album.

## Next: Step 2 — real local audio playback

Wire actual decoding and output using pure-Rust crates only:

- `rodio` — audio output (CPAL-based, no external binaries)
- `lofty` — tag/metadata reading (MP3, FLAC, OGG, WAV, …)
- `walkdir` — recursive music-folder scanning
- `rfd` — native folder picker dialogs

Scope: scan a chosen folder into the real library (replacing the placeholder
tracks), stream playback through the existing transport state, keep seek /
volume / mute / next / previous driving real audio, and persist the library
index locally in a lightweight format.

Later steps (out of scope for now): playlist persistence, favorites storage,
real synced lyrics (LRC parsing), and a release binary size pass.
