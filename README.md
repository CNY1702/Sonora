# Sonora

A lightweight, fast desktop music player for Windows built in Rust with `egui` and `rodio` — supporting both local audio libraries and instant online YouTube search and streaming.

## Features
- **Instant Online Search & Streaming:** Search YouTube and stream audio in ~1.3–1.5s via `yt-dlp` with HTTP range playback and automatic queue prefetching.
- **Local Music Library:** Scan and play local `MP3`, `FLAC`, `WAV`, `OGG`, and `M4A` files alongside online tracks.
- **Playlists & Liked Songs:** Save online or local tracks to custom playlists and Liked Songs with lightweight JSON persistence.
- **Synced & Multilingual Lyrics:** Live lyrics panel with full support for Latin, Chinese, Korean (Hangul), and Japanese characters.
- **Ultra-Low Resource Usage:** Throttled repaint loop keeps steady background playback at ~1–2% CPU, ~0% GPU, and ~160 MB RAM, with automatic display/sleep wake lock during playback.

## Quick Start (Windows)
1. Download the latest `Sonora-v1.2.2-win64.zip` from the [**Releases**](https://github.com/<your-username>/<repo-name>/releases) page.
2. *(Optional)* Before extracting, right-click the `.zip` file → **Properties** → check **Unblock** → **Apply** → **OK** to prevent the Windows SmartScreen prompt.
3. Extract the folder and double-click `Sonora.exe` to run.
   - *If Windows SmartScreen appears, click **More info** → **Run anyway**.*

## Building from Source
### Prerequisites
- [Rust toolchain](https://rustup.rs/) (stable, MSVC target on Windows)
- `yt-dlp.exe` and a JS runtime (`deno.exe` or `qjs.exe`) placed next to the compiled executable for online search/streaming

### Build & Run
```powershell
cargo build --release
