//! Real audio playback via `rodio` (pure-Rust symphonia decoding), with a
//! graceful simulation fallback for demo tracks that have no file on disk.

use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rodio::{Decoder, DeviceSinkBuilder, Player, Source};
// cpal re-exported through rodio (same version, no duplicate dependency).
use rodio::cpal;
use rodio::cpal::traits::{DeviceTrait, HostTrait};

/// Bytes handed to rodio before playback may begin: 32 KB is ~2 seconds of
/// M4A audio — enough for symphonia's format probe (container header plus a
/// first packet) to succeed, so playback starts on the very first network
/// packets while the background pump keeps streaming the rest.
pub const STREAM_INITIAL_BYTES: usize = 8 * 1024;

/// How many bytes the format probe may consume before we conclude the
/// stream is not progressively decodable (e.g. a non-streamable MP4 whose
/// `Decoder::new` would otherwise read/hang forever). Exceeding this while
/// still probing fails the open immediately so callers can fall back.
/// 2 MB gives valid itag=18 muxed MP4s headroom for symphonia to reach the
/// first AAC audio frame past the moov atom and video frames.
pub const STREAM_PROBE_LIMIT: u64 = 16 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Growable shared stream buffer
// ---------------------------------------------------------------------------

/// State shared between the downloader thread and any reader cursors.
#[derive(Default)]
struct StreamBufferState {
    /// Received bytes, in stream order.
    data: Vec<u8>,
    /// Set when the download finished (data is now complete) or failed.
    finished: bool,
    /// Live-stream cap: when Some, `push` drops the OLDEST bytes once the
    /// buffer exceeds this size so a multi-hour live radio stream keeps
    /// RAM flat. `trimmed` counts how many bytes were dropped; cursors add
    /// it back to translate absolute stream offsets into buffer indices.
    max_len: Option<usize>,
    /// Bytes dropped from the front due to the live cap.
    trimmed: usize,
}

/// A growable, thread-shared byte buffer for progressive playback: the
/// download thread appends while rodio's decode thread reads. Blocked
/// readers wait on the condvar until more data arrives (or the buffer is
/// aborted), so the decoder can start as soon as the first
/// `STREAM_INITIAL_BYTES` are present.
pub struct StreamBuffer {
    state: Mutex<StreamBufferState>,
    data_available: Condvar,
    /// Set when any reader is aborted (track switch): wakes blocked readers
    /// and makes subsequent blocking reads return EOF immediately.
    aborted: Mutex<bool>,
    /// True while `Decoder::new` is still probing the format (before the
    /// first successful decode setup). The cursor tracks bytes consumed
    /// during this window and errors once they exceed `STREAM_PROBE_LIMIT`,
    /// so a non-streamable MP4 fails the open instead of hanging forever.
    initial_probe_mode: AtomicBool,
    probe_limit: std::sync::atomic::AtomicU64,
    /// Live-stream re-buffer hysteresis (see `set_refill_target`): when the
    /// decoder catches up with the pump mid-stream, hold reads back until
    /// the buffer has re-filled to this many bytes so playback resumes in
    /// multi-second stretches. `None` (normal downloads) disables it.
    refill_target: Mutex<Option<usize>>,
}

impl StreamBuffer {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(StreamBufferState::default()),
            data_available: Condvar::new(),
            aborted: Mutex::new(false),
            initial_probe_mode: AtomicBool::new(true),
            probe_limit: std::sync::atomic::AtomicU64::new(STREAM_PROBE_LIMIT),
            refill_target: Mutex::new(None),
        }
    }

    /// Enable underrun hysteresis for a live stream: once the reader
    /// catches up with the pump, reads block until `bytes` have buffered
    /// again (or the stream dies). Call before the first push.
    pub fn set_refill_target(&self, bytes: usize) {
        self.refill_target.lock().unwrap().replace(bytes);
    }

    pub fn set_probe_limit(&self, bytes: u64) {
        self.probe_limit.store(bytes, Ordering::SeqCst);
    }

    /// Called once `Decoder::new` succeeded: the format is decodable, so
    /// the probe-size guard no longer applies.
    pub fn finish_probe(&self) {
        self.initial_probe_mode.store(false, Ordering::SeqCst);
    }

    /// True while the format probe is still in flight.
    fn is_probing(&self) -> bool {
        self.initial_probe_mode.load(Ordering::SeqCst)
    }

    /// Downloader side: append the next chunk of stream data. When a live
    /// cap is set, the oldest bytes beyond the cap are dropped so RAM stays
    /// flat over multi-hour listening (the decoder only ever reads near the
    /// head of a live stream, so trimmed bytes are never re-read).
    pub fn push(&self, chunk: Vec<u8>) {
        let mut state = self.state.lock().unwrap();
        state.data.extend_from_slice(&chunk);
        if let Some(cap) = state.max_len {
            if state.data.len() > cap {
                let drop = state.data.len() - cap;
                state.data.drain(..drop);
                state.trimmed += drop;
            }
        }
        self.data_available.notify_all();
    }

    /// Enable the live-stream byte cap (`bytes` of history retained).
    /// Called before the first push of a live radio stream.
    pub fn set_live_cap(&self, bytes: usize) {
        self.state.lock().unwrap().max_len = Some(bytes);
    }

    /// Downloader side: mark the buffer complete. Shrinks the backing
    /// `Vec` so excess capacity returns to the allocator immediately —
    /// a completed multi-MB stream would otherwise hold up to ~1MB of
    /// unused headroom per track until dropped.
    pub fn finish(&self) {
        let mut state = self.state.lock().unwrap();
        state.finished = true;
        state.data.shrink_to_fit();
        self.data_available.notify_all();
    }

    /// Wake all blocked readers and make future reads return EOF. Called
    /// when playback moves on so a stalled network read cannot keep a
    /// decode chain (and its thread) blocked forever.
    pub fn abort(&self) {
        {
            let mut state = self.state.lock().unwrap();
            state.finished = true;
            self.data_available.notify_all();
        }
        *self.aborted.lock().unwrap() = true;
    }

    /// True once this buffer was aborted (track switched away).
    pub fn is_aborted(&self) -> bool {
        *self.aborted.lock().unwrap()
    }

    /// True once the download finished (complete, failed, or aborted): no
    /// more bytes will ever arrive.
    pub fn is_finished(&self) -> bool {
        self.state.lock().unwrap().finished
    }

    /// Wait until absolute stream offset `target` is readable (accounting
    /// for live-cap trims), or the buffer is finished/aborted. Returns the
    /// buffer-local available length; 0 when aborted.
    fn wait_for(&self, target: usize) -> usize {
        let mut state = self.state.lock().unwrap();
        loop {
            if *self.aborted.lock().unwrap() {
                return 0;
            }
            let local_target = target.saturating_sub(state.trimmed);
            if state.data.len() >= local_target || state.finished {
                return state.data.len();
            }
            // Bounded waits keep the wait loop responsive to `abort()`,
            // which flips a SEPARATE mutex (this wait holds `state`).
            let (guard, _timeout) = self
                .data_available
                .wait_timeout(state, Duration::from_millis(250))
                .unwrap();
            state = guard;
        }
    }

    /// True when no more bytes will EVER arrive: the download completed,
    /// failed, or the buffer was aborted (track switched away). While this
    /// is false, a read that finds no buffered bytes must WAIT instead of
    /// reporting EOF — returning `Ok(0)` mid-download makes rodio tear down
    /// the decoder and empty the sink, which the app misreads as
    /// end-of-track (the instant-skip bug).
    fn stream_dead(&self) -> bool {
        *self.aborted.lock().unwrap() || self.state.lock().unwrap().finished
    }

    /// Total length if the download already completed.
    pub fn final_len(&self) -> Option<usize> {
        let state = self.state.lock().unwrap();
        if state.finished {
            Some(state.data.len())
        } else {
            None
        }
    }

    /// Bytes currently buffered (received so far), for stats display.
    /// `try_lock` so the UI never blocks on the pump thread; falls back to
    /// 0 while the pump holds the lock (next frame catches up).
    pub fn buffered_len(&self) -> usize {
        self.state.try_lock().map(|s| s.data.len()).unwrap_or(0)
    }

    /// Same as `buffered_len` (alias kept for the UI telemetry shim).
    pub fn buffered_len_try(&self) -> usize {
        self.buffered_len()
    }

    /// Snapshot of everything received so far (used to persist a completed
    /// stream into the on-disk cache).
    pub fn snapshot(&self) -> Vec<u8> {
        self.state.lock().unwrap().data.clone()
    }

    /// Read `up_to` bytes starting at `offset`. Blocks while the download
    /// is still in flight: an empty result means EOF ONLY when the buffer
    /// is finished or aborted — never merely because the decoder caught up
    /// with the downloader.
    fn read_at(&self, offset: usize, up_to: usize) -> Vec<u8> {
        loop {
            let available = self.wait_for(offset + 1);
            if available == 0 && self.is_aborted() {
                // Aborted (track switch): EOF immediately.
                return Vec::new();
            }
            // Translate the absolute stream offset into buffer-local
            // coordinates (live-cap trims shift the window forward). A
            // cursor position below the trim point means the reader fell
            // behind the live window: clamp to the front of the buffer
            // rather than starving.
            let local = {
                let state = self.state.lock().unwrap();
                offset.saturating_sub(state.trimmed)
            };
            if local < available {
                let end = (local + up_to).min(available);
                let state = self.state.lock().unwrap();
                return state.data[local..end].to_vec();
            }
            // offset >= available: the reader caught up with the download.
            // If the download is genuinely complete (or failed), that's EOF.
            // Otherwise WAIT for the next chunk — the pump thread's next
            // push() (or finish()/abort()) wakes us via the condvar.
            if self.stream_dead() {
                return Vec::new();
            }
            // Underrun hysteresis (live radio): instead of playing every
            // tiny chunk the moment it lands (per-packet stutter), wait
            // until the pump has re-buffered the refill target (~3-4 s of
            // audio) before resuming. This branch is only reached when the
            // reader is AT the head (local >= available), i.e. a true
            // underrun, and `finished` streams were exempted above.
            if let Some(refill) = self.refill_target.lock().unwrap().as_ref() {
                if available < *refill {
                    std::thread::sleep(Duration::from_millis(25));
                    continue;
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Default for StreamBuffer {
    fn default() -> Self {
        Self::new()
    }
}

/// A `Read + Seek` view over a `StreamBuffer`, sized by the (probed) total
/// stream length so symphonia sees a normal seekable file. Reads ahead of
/// the buffered prefix block until the downloader catches up.
pub struct StreamCursor {
    buffer: Arc<StreamBuffer>,
    /// Position of the next read.
    pos: usize,
    /// Total stream size in bytes.
    len: u64,
    /// Bytes requested from the cursor while the format probe is still
    /// running (reset conceptually when `finish_probe` flips the flag).
    probe_consumed: u64,
}

impl StreamCursor {
    pub fn new(buffer: Arc<StreamBuffer>, len: u64) -> Self {
        Self {
            buffer,
            pos: 0,
            len,
            probe_consumed: 0,
        }
    }
}

impl Read for StreamCursor {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos as u64 >= self.len {
            eprintln!("StreamCursor::read EOF pos={} len={}", self.pos, self.len);
            return Ok(0);
        }
        // Read in bounded slices: a large decode-side buffer request still
        // returns as soon as any byte is available.
        let want = buf.len().min(64 * 1024);
        let chunk = self.buffer.read_at(self.pos, want);
        if chunk.is_empty() {
            // read_at returns empty ONLY when the stream is dead (finished
            // or aborted) — it blocks otherwise. So this is a genuine EOF.
            return Ok(0);
        }
        buf[..chunk.len()].copy_from_slice(&chunk);
        self.pos += chunk.len();
        // While the format probe is still running, cap how many bytes the
        // decoder actually consumes: a non-streamable MP4 keeps scanning
        // forward (and would hang "Loading stream..." forever). Only real
        // delivered bytes count — a large request that returned little must
        // not eat the budget. Past the limit, error out so the open fails
        // and callers fall back immediately.
        if self.buffer.is_probing() {
            self.probe_consumed += chunk.len() as u64;
            if self.probe_consumed > self.buffer.probe_limit.load(Ordering::SeqCst) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "stream not progressively decodable (probe exceeded limit)",
                ));
            }
        }
        Ok(chunk.len())
    }
}

impl Seek for StreamCursor {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        // Unknown-length streams can't seek from the end: `u64::MAX as i64`
        // wraps to -1 and silently produces a bogus target.
        if matches!(pos, SeekFrom::End(_)) && self.len == u64::MAX {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "cannot seek from end of unknown-length stream",
            ));
        }
        let base = self.pos as i64;
        let target = match pos {
            SeekFrom::Start(offset) => offset as i64,
            SeekFrom::Current(delta) => base + delta,
            SeekFrom::End(delta) => self.len as i64 + delta,
        };
        if target < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cannot seek before start",
            ));
        }
        self.pos = target as usize;
        if matches!(pos, SeekFrom::Start(0)) {
            self.probe_consumed = 0;
        }
        Ok(self.pos as u64)
    }
}

/// Clonable handle to abort a `StreamBuffer` (wakes blocked readers, makes
/// further reads return EOF). Held by the app so a track switch can always
/// unblock a network-stalled decode thread.
#[derive(Clone)]
pub struct StreamAbortHandle {
    buffer: Arc<StreamBuffer>,
}

impl StreamAbortHandle {
    pub fn new(buffer: Arc<StreamBuffer>) -> Self {
        Self { buffer }
    }

    /// The shared stream buffer this handle guards: the seek fallback
    /// rebuilds a fresh `StreamCursor` + decoder over it when the active
    /// stream's decoder can't `try_seek`.
    pub fn buffer(&self) -> Arc<StreamBuffer> {
        self.buffer.clone()
    }

    pub fn abort(&self) {
        self.buffer.abort();
    }

    /// True once the stream buffer received all bytes (or was aborted).
    pub fn is_finished(&self) -> bool {
        self.buffer.is_finished()
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Transport {
    Stopped,
    Playing,
    Paused,
}

impl fmt::Display for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Transport::Stopped => write!(f, "Stopped"),
            Transport::Playing => write!(f, "Playing"),
            Transport::Paused => write!(f, "Paused"),
        }
    }
}

enum Backend {
    /// Real rodio output. The Player sits in an Arc (every rodio method
    /// takes &self) so a cloneable handle can be shared with the
    /// minimized-playback monitor thread.
    Live {
        player: std::sync::Arc<Player>,
        _sink: rodio::MixerDeviceSink,
    },
    /// No audio device or initialization failed; fall back to a wall-clock
    /// simulation so the UI remains fully usable.
    Simulated,
}

/// What is loaded in the player right now. Online (YouTube) tracks stream
/// from an in-memory buffer of the decoded-source bytes instead of a file.
#[derive(PartialEq, Clone)]
pub enum PlaybackSource {
    /// A local file on disk.
    File(PathBuf),
    /// Fully-buffered remote audio bytes (m4a/webm/opus), decoded on play.
    OnlineBytes,
    /// A demo/placeholder track with no real audio.
    Demo,
}

pub struct AudioPlayer {
    backend: Backend,
    pub transport: Transport,
    /// None for live playback (rodio tracks position); Some for simulation.
    sim_position: Duration,
    pub duration: Duration,
    pub volume: f32,
    pub muted: bool,
    /// What is currently loaded (file path / online buffer / demo).
    pub source: PlaybackSource,
    /// Path of the file currently loaded, if any.
    pub current_path: Option<PathBuf>,
    /// True while the current track came from an online (YouTube) stream.
    pub streaming: bool,
    /// Abort handle for the active progressive online stream.
    stream_abort: Option<StreamAbortHandle>,
    /// Reported audio format of the active track (sample rate Hz,
    /// channel count, container/codec label) for the stats overlay.
    pub active_format: Option<(u32, u16, String)>,
    /// Shared live-radio PCM receiver `(rx, sample_rate, channels)` so
    /// switching audio output devices can re-attach the live stream to the
    /// new sink without re-connecting HTTP or re-buffering.
    pub live_shared_source: Option<
        std::sync::Arc<std::sync::Mutex<Box<dyn rodio::Source<Item = f32> + Send>>>,
    >,
    /// Set by `tick()` when the online stream's sink emptied far short of
    /// the expected duration (mid-stream decode/read error). Consumed by
    /// the app to surface an error instead of silently auto-skipping.
    pub stream_premature_end: bool,
    last_tick: Option<Instant>,
    /// Currently selected output device name; `None` = OS default.
    selected_output: Option<String>,
    /// Resolved human-readable label of the active output device (name +
    /// sample rate when exposed by cpal), used by the Stats for Nerds panel.
    active_device_label: Option<String>,
    /// Set when a device switch interrupted an ONLINE stream: (position,
    /// was_playing). The app consumes this via `take_online_resume` to
    /// re-resolve and re-dispatch the stream at the exact position, so
    /// switching devices never loses the song.
    pending_online_resume: Option<(Duration, bool)>,
    /// True while a startup session restore is in flight: sources are
    /// appended PAUSED and SILENT (volume 0) so the freshly-decoded audio
    /// never pops out loud before the seek lands; the volume is restored
    /// only after pause + try_seek have completed.
    silent_restore: bool,
    /// Moment of the last accepted seek (drag/click on the seek bar,
    /// seek_seconds, or an explicit seek to 0). A seek can transiently
    /// empty the sink or report position 0 while the decoder re-buffers —
    /// `tick()` must never read that as "track ended" and auto-advance.
    /// The grace window covers the decode/re-buffer gap.
    last_seek_at: Option<Instant>,
    /// True once samples for the CURRENT track have actually been observed
    /// playing in the sink (`!player.empty()` seen by tick()). Reset by
    /// play_file / play_audio_stream / stop. While false — e.g. an online
    /// stream still in its "starting…" buffering phase — an empty sink
    /// must NEVER be read as end-of-track, otherwise tick() returns true
    /// on the very first frames and the queue chain-skips uncontrollably.
    has_started_playback: bool,
    /// True while the active source is a LIVE radio stream: tick() never
    /// reports end-of-track (radio never "finishes"), and the UI hides the
    /// seek/scrub controls. Set by `play_live_stream`, cleared by
    /// play_file / play_audio_stream / stop.
    pub is_live_stream: bool,
}

impl Default for AudioPlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioPlayer {
    pub fn new() -> Self {
        let backend = match DeviceSinkBuilder::open_default_sink() {
            Ok(sink) => {
                let player = std::sync::Arc::new(Player::connect_new(sink.mixer()));
                Backend::Live {
                    player,
                    _sink: sink,
                }
            }
            Err(err) => {
                eprintln!("audio: falling back to simulated playback ({err})");
                Backend::Simulated
            }
        };
        let active_device_label = Self::query_default_device_label();
        Self {
            backend,
            transport: Transport::Stopped,
            sim_position: Duration::ZERO,
            duration: Duration::ZERO,
            volume: 0.8,
            muted: false,
            source: PlaybackSource::Demo,
            current_path: None,
            streaming: false,
            stream_abort: None,
            active_format: None,
            live_shared_source: None,
            stream_premature_end: false,
            last_tick: None,
            selected_output: None,
            active_device_label,
            pending_online_resume: None,
            silent_restore: false,
            last_seek_at: None,
            has_started_playback: false,
            is_live_stream: false,
        }
    }

    fn format_device_label(device: &cpal::Device) -> Option<String> {
        let name = device.description().ok()?.name().to_owned();
        if let Ok(cfg) = device.default_output_config() {
            let rate = cfg.sample_rate();
            Some(format!("{name} ({rate} Hz)"))
        } else {
            Some(name)
        }
    }

    fn query_default_device_label() -> Option<String> {
        cpal::default_host()
            .default_output_device()
            .as_ref()
            .and_then(Self::format_device_label)
    }

    /// Actual active output device name (and sample rate when exposed by
    /// cpal), falling back to `"System Default"`.
    pub fn active_device_label(&self) -> String {
        self.active_device_label
            .clone()
            .or_else(|| self.selected_output.clone())
            .unwrap_or_else(|| "System Default".to_owned())
    }

    /// Names of every available audio output device on the system
    /// (speakers, headphones, Bluetooth, HDMI, ...). Empty when the host
    /// cannot enumerate devices.
    pub fn list_output_devices(&self) -> Vec<String> {
        match cpal::default_host().output_devices() {
            Ok(devices) => devices
                .filter_map(|d| {
                    d.description()
                        .ok()
                        .map(|desc| desc.name().to_owned())
                })
                .collect(),
            Err(err) => {
                eprintln!("audio: cannot enumerate output devices ({err})");
                Vec::new()
            }
        }
    }

    /// The currently selected output device name; `None` = system default.
    pub fn selected_output_device(&self) -> Option<&String> {
        self.selected_output.as_ref()
    }

    /// Clear the selected-device name so the UI label reads "System
    /// Default". Used when a saved device vanished and the startup
    /// restoration fell back to the OS default sink.
    pub fn clear_selected_output(&mut self) {
        self.selected_output = None;
    }

    /// Rebuild the output stream on the device called `device_name`
    /// (`None` = system default) and seamlessly resume the current track:
    /// the live sink is replaced, and whatever was loaded — a local file
    /// or an online stream — restarts at its exact playback position with
    /// volume and mute state preserved. Online streams cannot resume
    /// mid-buffer through a new decoder, so they restart from the current
    /// reported position via the local-file fallback when possible and
    /// otherwise just pause-retain; the UI stays consistent either way.
    ///
    /// Returns `true` when the requested named device could NOT be selected
    /// as-is — either it doesn't exist (fell back to System Default) or no
    /// usable device was found at all. The caller uses this to clear the
    /// stale persisted device name; `false` means the request (default or
    /// named) was honored exactly.
    pub fn set_output_device(&mut self, device_name: Option<String>) -> bool {
        // Find the requested device (or the OS default). A requested name
        // that no longer exists (unplugged headphones / disconnected
        // Bluetooth) falls back cleanly to the OS DEFAULT device instead of
        // leaving the old sink in place with a stale selection: the caller
        // detects the fallback via the returned bool and clears the stale
        // persisted choice.
        let host = cpal::default_host();
        let mut fell_back_to_default = false;
        let device = if let Some(name) = &device_name {
            match host.output_devices().ok().and_then(|mut devs| {
                devs.find(|d| {
                    d.description()
                        .map(|desc| desc.name() == name)
                        .unwrap_or(false)
                })
            }) {
                Some(found) => Some(found),
                None => {
                    eprintln!(
                        "audio: saved output device {:?} not found — falling back to System Default",
                        name
                    );
                    fell_back_to_default = true;
                    host.default_output_device()
                }
            }
        } else {
            host.default_output_device()
        };
        let Some(device) = device else {
            // No default device either (or the named one vanished with no
            // fallback available): keep the current sink and DON'T update
            // `selected_output`, so the UI label keeps reflecting reality.
            // Report failure so a stale persisted name is cleared.
            eprintln!("audio: output device not found: {:?}", device_name);
            return true;
        };
        // Capture the resolved device label before moving `device` into the sink builder.
        let resolved_label = Self::format_device_label(&device);
        // Open the new sink first so the old one stays alive on failure.
        let new_sink = match rodio::DeviceSinkBuilder::from_device(device) {
            Ok(builder) => match builder.open_stream() {
                Ok(sink) => sink,
                Err(err) => {
                    eprintln!("audio: cannot open {:?} ({err})", device_name);
                    return true;
                }
            },
            Err(err) => {
                eprintln!("audio: cannot configure {:?} ({err})", device_name);
                return true;
            }
        };
        // Snapshot playback state before tearing down the old stream.
        let was_playing = self
            .live_player()
            .map(|p| !p.is_paused())
            .unwrap_or(self.transport == Transport::Playing);
        let pos = self.position();
        let duration = self.duration;
        // Online streams hold a decoder wired to the old mixer: switching
        // devices means re-decoding from scratch is impossible, so abort
        // the stream pump and let the caller re-resolve the track.
        let was_streaming = self.source == PlaybackSource::OnlineBytes;
        let live_shared = if self.is_live_stream {
            self.live_shared_source.clone()
        } else {
            None
        };
        if live_shared.is_none() {
            self.abort_current_stream();
        }
        let new_player = std::sync::Arc::new(Player::connect_new(new_sink.mixer()));
        if let Some(shared) = live_shared {
            new_player.set_volume(self.effective_volume());
            new_player.append(SharedLiveSource(shared));
            if was_playing {
                new_player.play();
                self.transport = Transport::Playing;
            } else {
                new_player.pause();
                self.transport = Transport::Paused;
            }
            self.is_live_stream = true;
            self.backend = Backend::Live {
                player: new_player,
                _sink: new_sink,
            };
            self.selected_output = device_name;
            self.active_device_label = resolved_label;
            return fell_back_to_default;
        }
        self.backend = Backend::Live {
            player: new_player,
            _sink: new_sink,
        };
        self.selected_output = device_name;
        self.active_device_label = resolved_label;
        // a freshly constructed Player starts at rodio's default volume,
        // which would either blare or go silent until the source reloads.
        if let Some(player) = self.live_player() {
            player.set_volume(self.effective_volume());
            // Park the new sink PAUSED before anything is appended, so no
            // sample can escape while the source reloads and seeks.
            player.pause();
        }
        // Resume the loaded track on the new device.
        let is_local_file = matches!(self.source, PlaybackSource::File(_))
            && self.current_path.is_some()
            && !was_streaming;
        if is_local_file {
            let path = self.current_path.clone().unwrap();
            // Silent-restore window: play_file appends the decoder PAUSED
            // and muted, then finish_silent_restore seeks (while still
            // muted) and restores the volume — a sample-perfect transfer
            // with no audible blip and no 0:00 reset.
            self.begin_silent_restore();
            self.play_file(&path, duration);
            // Seek to the EXACT elapsed position (absolute, not a
            // fraction) so the resume point is sample-accurate.
            self.finish_silent_restore(pos);
            if was_playing {
                self.play();
            } else {
                self.pause();
            }
        } else if was_streaming {
            // Online streams hold a decoder wired to the old mixer: the
            // app re-resolves and re-dispatches the stream (see
            // take_online_resume) so the song continues at the exact
            // position on the new device instead of stopping.
            self.pending_online_resume = Some((pos, was_playing));
            // Keep the transport/timing visible while the re-resolve is in
            // flight: the app will flag buffering and reset as needed.
            self.transport = Transport::Stopped;
            self.sim_position = pos;
            self.duration = duration;
        } else {
            // Demo / unknown source: keep UI timing consistent via the
            // simulated clock at the same position; playback state
            // (paused/playing) is preserved so the next play or
            // re-resolve resumes correctly.
            if was_playing {
                self.transport = Transport::Playing;
            } else if pos > Duration::ZERO {
                self.transport = Transport::Paused;
            }
            self.sim_position = pos;
            self.duration = duration;
            self.last_tick = was_playing.then(Instant::now);
        }
        // false = the request was honored exactly (named device found, or
        // the caller asked for the default); true = fell back / failed.
        fell_back_to_default
    }

    /// Consume the pending online-stream resume marker set by
    /// `set_output_device`: (position to seek to, was playing).
    pub fn take_online_resume(&mut self) -> Option<(Duration, bool)> {
        self.pending_online_resume.take()
    }

    fn live_player(&self) -> Option<&Player> {
        match &self.backend {
            Backend::Live { player, .. } => Some(player.as_ref()),
            Backend::Simulated => None,
        }
    }

    /// Replace the live Player with a fresh one on the SAME device mixer.
    /// rodio's mixer wraps every appended source in a UniformSourceIterator
    /// whose SampleRateConverter is bootstrapped from the source's reported
    /// rate; a stale 22050 Hz radio queue that gets stop()ed while the next
    /// 44100 Hz source is appended can leave the converter (and the queue's
    /// rate peeking) locked to the old rate — the next song then plays at
    /// half speed. A brand-new Player starts with a clean queue + converter
    /// chain, so whatever is appended next is resampled from ITS OWN rate.
    /// Must be called while the transport is being torn down anyway (before
    /// any append); in-flight sample-rate/channel changes on the SAME source
    /// are not affected.
    fn recreate_player(&mut self) -> Option<std::sync::Arc<Player>> {
        // Take the sink out of the backend so it can be moved into the new
        // one (MixerDeviceSink is not Clone; the mixer it hands out stays
        // valid for as long as the sink itself is alive).
        let (old_player, sink) = match std::mem::replace(
            &mut self.backend,
            Backend::Simulated,
        ) {
            Backend::Live { player, _sink } => (player, _sink),
            Backend::Simulated => {
                // Never actually happens (we only call this from Live paths
                // guarded by live_player()), but restore state just in case.
                self.backend = Backend::Simulated;
                return None;
            }
        };
        let volume = old_player.volume();
        let was_paused = old_player.is_paused();
        let new_player = std::sync::Arc::new(Player::connect_new(sink.mixer()));
        old_player.stop(); // silence the old queue's residual sounds
        new_player.set_volume(volume);
        if was_paused {
            new_player.pause();
        }
        self.backend = Backend::Live {
            player: new_player.clone(),
            _sink: sink,
        };
        Some(new_player)
    }

    /// Cloneable handle to the live rodio player for the minimized-playback
    /// monitor thread. `None` under the simulated backend. All rodio
    /// methods take `&self`, so the Arc can be polled from any thread.
    pub fn monitor_handle(&self) -> Option<std::sync::Arc<Player>> {
        match &self.backend {
            Backend::Live { player, .. } => Some(player.clone()),
            Backend::Simulated => None,
        }
    }

    /// Public view of the live rodio player, for callers that need to push
    /// an initial volume/mute level right after restoring persisted state.
    pub fn live_player_pub(&self) -> Option<&Player> {
        self.live_player()
    }

    /// Whether the live rodio sink is currently PAUSED while the app
    /// believes a track is loaded (transport != Stopped). Used by the UI
    /// loop as a device-switch safety net: a sink that ended up paused
    /// after a source append + seek (the WASAPI empty-buffer race) is
    /// resumed by `resume_sink_if_paused`.
    pub fn is_sink_paused(&self) -> bool {
        match &self.backend {
            Backend::Live { player, .. } => {
                self.transport != Transport::Stopped && player.is_paused()
            }
            Backend::Simulated => false,
        }
    }

    /// Explicitly resume the live sink (sink.play()). No-ops on the
    /// simulated backend. Called by the UI loop's paused-safety check.
    pub fn resume_sink(&mut self) {
        if let Some(player) = self.live_player() {
            player.play();
        }
        if self.transport == Transport::Paused {
            self.transport = Transport::Playing;
            self.last_tick = Some(Instant::now());
        }
    }

    /// Load and immediately play a file. Falls back to simulation timing if
    /// the file cannot be decoded (or no device is available).
    pub fn play_file(&mut self, path: &Path, duration: Duration) -> bool {
        // Build the decoder first so the backend borrow ends before the
        // &mut self abort call below.
        let live_decoder = match &self.backend {
            Backend::Live { .. } => {
                let file = match std::fs::File::open(path) {
                    Ok(f) => f,
                    Err(err) => {
                        eprintln!("audio: cannot open {}: {err}", path.display());
                        return false;
                    }
                };
                // Streamed through a small buffer instead of slurping the
                // whole file into RAM. Hints let symphonia skip format
                // probing and pick the right demuxer directly; fall back
                // to plain probing if hinted decoding fails.
                let reader = std::io::BufReader::new(file);
                let byte_len = reader
                    .get_ref()
                    .metadata()
                    .map(|m| m.len())
                    .unwrap_or(0);
                let hint = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase());
                let decoded = match hint {
                    Some(ext) => match rodio::Decoder::builder()
                        .with_data(reader)
                        .with_byte_len(byte_len)
                        .with_seekable(true)
                        .with_hint(&ext)
                        .build()
                    {
                        Ok(d) => Ok(d),
                        Err(_) => match std::fs::File::open(path) {
                            Ok(retry) => Decoder::new(std::io::BufReader::new(retry)),
                            Err(err) => {
                                eprintln!("audio: cannot reopen {}: {err}", path.display());
                                Err(rodio::decoder::DecoderError::IoError(err.to_string()))
                            }
                        },
                    },
                    None => Decoder::new(reader),
                };
                match decoded {
                    Ok(d) => Some(d),
                    Err(err) => {
                        eprintln!("audio: cannot decode {}: {err}", path.display());
                        return false;
                    }
                }
            }
            Backend::Simulated => None,
        };
        if let Some(decoder) = live_decoder {
            // Switching to a local file: drop the online stream's buffer +
            // abort handles so the multi-MB buffer frees immediately.
            self.abort_current_stream();
            self.streaming = false;
            // Reported audio format for the stats overlay: the container
            // label comes from the file extension (rodio doesn't expose
            // the concrete codec name).
            self.active_format = Some((
                decoder.sample_rate().get(),
                decoder.channels().get(),
                path.extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("audio")
                    .to_ascii_lowercase(),
            ));
            if let Some(player) = self.recreate_player() {
                // Startup session restore: a rodio sink starts playing the
                // moment append() is called. Pause AND mute BEFORE the
                // append so the freshly-decoded audio never pops out loud;
                // the seek + volume restore happen in finish_silent_restore.
                if self.silent_restore {
                    player.set_volume(0.0);
                    player.pause();
                }
                player.append(decoder);
                if !self.silent_restore {
                    player.set_volume(self.effective_volume());
                    player.play();
                }
            }
            if self.silent_restore {
                // Park paused until finish_silent_restore seeks + resumes.
                self.transport = Transport::Paused;
            } else {
                self.transport = Transport::Playing;
            }
            self.source = PlaybackSource::File(path.to_path_buf());
            self.current_path = Some(path.to_path_buf());
            self.streaming = false;
            self.is_live_stream = false;
            self.has_started_playback = false;
            // Never overwrite a valid metadata duration with ZERO (e.g. a
            // caller that couldn't read tags): keep the previous value so
            // the seek bar's total doesn't collapse.
            self.duration = if duration.is_zero() {
                self.duration
            } else {
                duration
            };
            true
        } else {
            self.sim_position = Duration::ZERO;
            self.duration = duration;
            self.transport = Transport::Playing;
            self.source = PlaybackSource::File(path.to_path_buf());
            self.current_path = Some(path.to_path_buf());
            self.streaming = false;
            self.is_live_stream = false;
            self.has_started_playback = false;
            self.last_tick = Some(Instant::now());
            true
        }
    }

    /// Simulated playback for demo/placeholder tracks with no file on disk.
    pub fn play_simulated(&mut self, duration: Duration) {
        self.sim_position = Duration::ZERO;
        self.duration = duration;
        self.transport = Transport::Playing;
        self.source = PlaybackSource::Demo;
        self.current_path = None;
        self.streaming = false;
        self.last_tick = Some(Instant::now());
        // Stop any live audio so the demo doesn't play over old output.
        if let Some(player) = self.live_player() {
            player.stop();
        }
        self.abort_current_stream();
    }

    /// Play a progressively-downloading online stream. The decoder was
    /// already built over the shared `StreamBuffer` on the download thread
    /// (format probing can block waiting for the first bytes); `abort`
    /// unblocks the underlying reads when playback moves to another track.
    /// `duration` is the track's known metadata duration (search/InnerTube);
    /// it wins whenever it is valid — some demuxers (e.g. progressive
    /// itag=18 MP4) report a truncated `total_duration()` — and the
    /// decoder-reported value is used only when metadata is missing.
    pub fn play_audio_stream(
        &mut self,
        source: Box<dyn rodio::Source<Item = f32> + Send>,
        abort: StreamAbortHandle,
        duration: Duration,
    ) -> bool {
        match &self.backend {
            Backend::Live { .. } => {
                let reported = source.total_duration().unwrap_or(Duration::ZERO);
                // New stream: clear any previous track's premature-end flag.
                self.stream_premature_end = false;
                // Reported audio format for the stats overlay: streams are
                // m4a (YouTube bestaudio) or webm/opus containers.
                self.active_format = Some((
                    source.sample_rate().get(),
                    source.channels().get(),
                    "m4a/webm (YouTube stream)".to_owned(),
                ));
                let Some(player) = self.recreate_player() else {
                    return false;
                };
                // Startup session restore: pause AND mute BEFORE the append
                // so the stream's first decoded samples stay silent until
                // the seek lands and the volume is restored.
                if self.silent_restore {
                    player.set_volume(0.0);
                    player.pause();
                }
                player.append(source);
                if !self.silent_restore {
                    player.set_volume(self.effective_volume());
                    player.play();
                }
                if self.silent_restore {
                    self.transport = Transport::Paused;
                } else {
                    self.transport = Transport::Playing;
                }
                self.source = PlaybackSource::OnlineBytes;
                self.current_path = None;
                self.streaming = true;
                self.is_live_stream = false;
                self.has_started_playback = false;
                self.stream_abort = Some(abort);
                // Metadata duration wins over a SHORTER decode-side estimate
                // (some demuxers, e.g. progressive itag=18 MP4, report a
                // truncated `total_duration()`), but the real decoded /
                // container duration wins over a SHORTER metadata value:
                // album shelf metadata can understate the true audio length
                // (e.g. 3:55 shown while the audio actually runs 3:58),
                // which made the seek bar end before the song did. max()
                // of both never shrinks a valid duration from either side.
                self.duration = if !duration.is_zero() && !reported.is_zero() {
                    duration.max(reported)
                } else if !duration.is_zero() {
                    duration
                } else {
                    reported.max(self.duration)
                };
                true
            }
            Backend::Simulated => {
                // No audio device: simulate timing so the UI still works.
                abort.abort();
                self.sim_position = Duration::ZERO;
                self.duration = duration;
                self.transport = Transport::Playing;
                self.source = PlaybackSource::OnlineBytes;
                self.current_path = None;
                self.has_started_playback = false;
                self.streaming = true;
                self.is_live_stream = false;
                self.last_tick = Some(Instant::now());
                true
            }
        }
    }

    /// Start a LIVE radio stream (ffmpeg PCM pipe or symphonia decoder
    /// over the byte-capped buffer). `is_live_stream` is set (tick() never
    /// fires end-of-track, the UI swaps the seek bar for the LIVE pill),
    /// the metadata duration is ignored (radio runs open-ended), and RAM
    /// stays flat over multi-hour listening.
    pub fn play_live_stream(
        &mut self,
        source: Box<dyn rodio::Source<Item = f32> + Send>,
        abort: StreamAbortHandle,
    ) -> bool {
        match &self.backend {
            Backend::Live { .. } => {
                self.stream_premature_end = false;
                self.active_format = Some((
                    source.sample_rate().get(),
                    source.channels().get(),
                    "live radio (ffmpeg PCM / aac stream)".to_owned(),
                ));
                let Some(player) = self.recreate_player() else {
                    return false;
                };
                let shared = std::sync::Arc::new(std::sync::Mutex::new(source));
                self.live_shared_source = Some(shared.clone());
                player.append(SharedLiveSource(shared));
                player.set_volume(self.effective_volume());
                player.play();
                self.transport = Transport::Playing;
                self.source = PlaybackSource::OnlineBytes;
                self.current_path = None;
                self.streaming = true;
                self.is_live_stream = true;
                self.has_started_playback = false;
                self.stream_abort = Some(abort);
                // Live streams have no meaningful duration; position keeps
                // running but the bar is replaced by the LIVE pill.
                self.duration = Duration::ZERO;
                true
            }
            Backend::Simulated => {
                abort.abort();
                self.sim_position = Duration::ZERO;
                self.duration = Duration::ZERO;
                self.transport = Transport::Playing;
                self.source = PlaybackSource::OnlineBytes;
                self.current_path = None;
                self.has_started_playback = false;
                self.streaming = true;
                self.is_live_stream = true;
                self.last_tick = Some(Instant::now());
                true
            }
        }
    }

    /// Unblock the current online stream's pending reads. Called when
    /// loading another track: rodio's `stop()` ends the source chain on its
    /// decode thread, but a network-stalled `read()` would keep that thread
    /// (and the connection) blocked forever.
    fn abort_current_stream(&mut self) {
        if let Some(abort) = self.stream_abort.take() {
            abort.abort();
        }
    }

    /// True once the active online stream's buffer received every byte
    /// (or was aborted) — used by `tick()` so a truncated/short stream whose
    /// sink emptied early still ends instead of hanging forever.
    fn stream_finished(&self) -> bool {
        self.stream_abort.as_ref().is_some_and(|a| a.is_finished())
    }

    /// Public mirror of `stream_finished` for UI hints (the seek-bar
    /// buffered-frontier marker hides once the download is complete).
    /// Also false when nothing is streaming.
    pub fn stream_buffer_finished(&self) -> bool {
        self.stream_abort
            .as_ref()
            .is_none_or(|a| a.is_finished())
    }

    /// Prepare the player for a newly selected online track while its
    /// stream is still buffering: stop the previous audio immediately,
    /// reset elapsed time / progress to 0:00 (so the old song's timestamp
    /// doesn't linger under the "Loading stream..." badge), and preset the
    /// duration from the track's metadata so the seek bar shows the right
    /// length from the first frame.
    pub fn reset_for_pending_stream(&mut self, duration: Duration) {
        self.abort_current_stream();
        if let Some(player) = self.live_player() {
            player.stop();
        }
        self.transport = Transport::Stopped;
        self.sim_position = Duration::ZERO;
        self.last_tick = None;
        self.duration = duration;
        self.stream_premature_end = false;
        self.has_started_playback = false;
    }

    /// Park a restored session's ONLINE track before any stream exists:
    /// preset the metadata duration + saved position so the seek bar, the
    /// elapsed label, and Stats for Nerds show the saved track exactly as
    /// it was at exit (3:10 at 1:23, not 0:00/0:00). Nothing is appended
    /// and the transport stays Stopped → the UI reads it as paused; the
    /// app re-resolves the stream on the first Play (paused_restart hook)
    /// and seeks straight back to the parked position.
    pub fn park_restored_stream(&mut self, duration: Duration, position: Duration) {
        self.abort_current_stream();
        if let Some(player) = self.live_player() {
            player.stop();
        }
        self.transport = Transport::Stopped;
        self.sim_position = position.min(duration);
        self.last_tick = None;
        self.duration = duration;
        self.stream_premature_end = false;
        self.has_started_playback = false;
    }

    /// The parked restored stream's saved playback position (position()
    /// reports ZERO while the transport is Stopped, so callers re-dispatch
    /// the stream must use this instead).
    pub fn parked_position(&self) -> Duration {
        self.sim_position
    }

    pub fn play(&mut self) {
        if self.transport == Transport::Playing {
            return;
        }
        if let Some(player) = self.live_player() {
            if self.source != PlaybackSource::Demo {
                player.play();
                self.transport = Transport::Playing;
                return;
            }
        }
        // Simulated resume.
        self.transport = Transport::Playing;
        self.last_tick = Some(Instant::now());
    }

    pub fn pause(&mut self) {
        if self.transport != Transport::Playing {
            return;
        }
        if let Some(player) = self.live_player() {
            if self.source != PlaybackSource::Demo {
                player.pause();
            }
        }
        self.transport = Transport::Paused;
        self.last_tick = None;
    }

    /// Begin a startup session restore: subsequent `play_file` /
    /// `play_audio_stream` calls append their source PAUSED and SILENT
    /// (volume 0.0) so nothing is audible while the decoder spins up and
    /// the saved position is sought. MUST be followed by
    /// `finish_silent_restore` (which restores the user's volume; calling
    /// `play()` remains the app's decision based on `was_playing`).
    pub fn begin_silent_restore(&mut self) {
        self.silent_restore = true;
        if let Some(player) = self.live_player() {
            // Mute the shared sink immediately: any previously queued
            // audio (and the next append) stays silent.
            player.set_volume(0.0);
            player.pause();
        }
    }

    /// True while the silent-restore window is open (appends are paused
    /// + muted).
    pub fn is_silent_restore_active(&self) -> bool {
        self.silent_restore
    }

    /// End the silent-restore window: seek to `position` while still
    /// paused and muted, then restore the user's volume. The ~5ms rodio
    /// control polling guarantees the mute was applied before any sample
    /// of the appended source could sound. Auto-resume (play()) is NOT
    /// called here — the caller plays explicitly when `was_playing` was
    /// true (with the volume already restored, so no pop is possible).
    pub fn finish_silent_restore(&mut self, position: Duration) {
        let was_silent = self.silent_restore;
        self.silent_restore = false;
        let Some(player) = self.live_player() else {
            return;
        };
        if was_silent {
            // Seek while paused + muted: no audible fragment is emitted.
            let _ = player.try_seek(position);
            // Restore the user's volume only AFTER pause + seek completed.
            player.set_volume(self.effective_volume());
        }
    }

    /// Reset transport to the start of the loaded track.
    /// Reset transport to the start of the loaded track. Drops the online
    /// stream's buffer/abort handles so the multi-MB audio buffer is freed
    /// immediately instead of lingering until the next track loads.
    pub fn stop(&mut self) {
        if let Some(player) = self.live_player() {
            player.stop();
        }
        self.transport = Transport::Stopped;
        self.sim_position = Duration::ZERO;
        self.last_tick = None;
        self.active_format = None;
        self.stream_premature_end = false;
        self.streaming = false;
        self.has_started_playback = false;
        self.is_live_stream = false;
        self.live_shared_source = None;
        self.abort_current_stream();
    }

    fn effective_volume(&self) -> f32 {
        if self.muted { 0.0 } else { self.volume }
    }

    pub fn set_volume(&mut self, value: f32) {
        self.volume = value.clamp(0.0, 1.0);
        if self.muted && self.volume > 0.0 {
            self.muted = false;
        }
        if let Some(player) = self.live_player() {
            player.set_volume(self.effective_volume());
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if let Some(player) = self.live_player() {
            player.set_volume(self.effective_volume());
        }
    }

    /// Seek to a fraction (0..1) of the track duration. Falls back to a
    /// position reset when the decoder cannot seek. Seek-to-start (target
    /// <= 250ms) NEVER relies on try_seek(ZERO) alone: a rodio/symphonia
    /// decoder at (or near) EOF can end up empty after a back-to-start
    /// seek, so the active source is restarted from 0:00 instead —
    /// play_file for local files, a rebuilt cursor+decoder for online
    /// streams — preserving the current play/pause state.
    pub fn seek(&mut self, fraction: f32) {
        let fraction = fraction.clamp(0.0, 1.0);
        if self.duration.is_zero() {
            return;
        }
        let target = self.duration.mul_f64(fraction as f64);
        // Online stream still downloading: a seek past the buffered frontier
        // would make rodio's Sink::try_seek BLOCK the calling thread (the
        // egui UI thread) on its feedback channel while the audio thread's
        // cursor read waits for bytes that haven't arrived — freezing the
        // whole window ("Not Responding"). Clamp the target to the safely
        // buffered range (minus a small margin so the demuxer's read-ahead
        // around the seek point stays buffered); a fully-buffered stream
        // (disk cache / finished download) clamps to itself, i.e. no-op.
        let target = self.clamp_to_buffered(target);
        // Arm the end-detection grace window BEFORE seeking: a seek (most
        // visibly to 0.0) can transiently empty the sink or report position
        // 0 while the decoder re-buffers, which tick() used to read as
        // "track ended" — skipping to the next song.
        self.last_seek_at = Some(Instant::now());
        // Seek-to-start: restart the current source from 0:00 outright.
        // try_seek(ZERO) alone can leave decoders empty/at-EOF; a fresh
        // append of the same source always plays from the top.
        if target <= Duration::from_millis(250) {
            let was_playing = self
            .live_player()
            .map(|p| !p.is_paused())
            .unwrap_or(self.transport == Transport::Playing);
            if self.source == PlaybackSource::OnlineBytes {
                self.restart_online_stream_at_zero(was_playing);
            } else if let Some(path) = self.current_path.clone() {
                // Local file: play_file rebuilds and appends from the top.
                let duration = self.duration;
                self.play_file(&path, duration);
                if !was_playing {
                    self.pause();
                }
            }
            // Re-arm the grace window: the restart gap must never read as
            // end-of-track.
            self.last_seek_at = Some(Instant::now());
            return;
        }
        // Clone the player Arc up front so the fallback branches can borrow
        // `self` mutably (restart_online_stream / play_file) afterwards.
        let live_player = match &self.backend {
            Backend::Live { player, .. } if self.source != PlaybackSource::Demo => {
                Some(player.clone())
            }
            _ => None,
        };
        if let Some(player) = live_player {
            let was_playing = !player.is_paused() || self.transport == Transport::Playing;
            if let Err(err) = player.try_seek(target) {
                if self.source == PlaybackSource::OnlineBytes {
                    eprintln!("audio: online seek failed, restarting stream ({err})");
                    self.restart_online_stream(&player, target);
                } else {
                    eprintln!("audio: seek failed, restarting track ({err})");
                    if let Some(path) = self.current_path.clone() {
                        let duration = self.duration;
                        self.play_file(&path, duration);
                        if let Some(p) = self.live_player() {
                            let _ = p.try_seek(target);
                            if was_playing {
                                p.play();
                            } else {
                                p.pause();
                            }
                        }
                    }
                }
            } else if was_playing {
                player.play();
            }
        } else {
            self.sim_position = target;
        }
    }

    /// Clamp an online-stream seek target to the currently buffered byte
    /// frontier (minus a margin so symphonia's demuxer can parse the sample
    /// table / fragment headers AROUND the seek point without waiting on
    /// the network). Non-streaming sources (local files, demo) and fully
    /// buffered streams return the target unchanged. Without this, a drag
    /// past the buffered end blocks the UI thread inside rodio's
    /// `try_seek` → audio-thread `StreamCursor::read` → `read_at` wait.
    fn clamp_to_buffered(&self, target: Duration) -> Duration {
        if self.source != PlaybackSource::OnlineBytes || self.duration.is_zero() {
            return target;
        }
        let Some(abort) = &self.stream_abort else {
            return target;
        };
        let buffer = abort.buffer();
        // Fully received: every offset is safe.
        if buffer.is_finished() {
            return target;
        }
        let buffered = buffer.buffered_len_try() as u64;
        if buffered == 0 {
            return Duration::ZERO.min(target);
        }
        // Byte offset for the requested position: the stream is one audio
        // track, so bytes are roughly proportional to duration. Hold back a
        // 128 KB margin (~4s of 256kbps audio) so the demuxer can read the
        // fragment headers before the seek point and a little audio after
        // it without stalling the decode thread.
        const SEEK_MARGIN_BYTES: u64 = 128 * 1024;
        let total = buffer
            .final_len()
            .map(|n| n as u64)
            .unwrap_or_else(|| {
                // Unknown total: estimate from duration — the clamp only
                // needs a monotone byte↔time mapping.
                self.duration.as_secs_f64().max(0.001) as u64 * 32 * 1024
            });
        let target_byte = if self.duration.as_secs_f64() > 0.0 {
            ((target.as_secs_f64() / self.duration.as_secs_f64()).clamp(0.0, 1.0)
                * total as f64) as u64
        } else {
            0
        };
        let max_byte = buffered.saturating_sub(SEEK_MARGIN_BYTES);
        if target_byte <= max_byte {
            return target;
        }
        // Past the frontier: clamp to the safe byte position (and at most
        // the reported duration).
        let clamped_frac = if total > 0 {
            (max_byte as f64 / total as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let clamped = self.duration.mul_f64(clamped_frac);
        clamped.min(self.duration)
    }

    /// Restart the active online stream at 0:00: rebuild a fresh cursor +
    /// decoder over the same shared buffer (which still holds all received
    /// bytes) and append it, preserving the play/pause transport. Used for
    /// seek-to-start, where try_seek(ZERO) can strand an empty sink.
    fn restart_online_stream_at_zero(&mut self, was_playing: bool) {
        let Some(abort) = self.stream_abort.clone() else {
            return;
        };
        let buffer = abort.buffer();
        let total = buffer.final_len().map(|n| n as u64);
        let cursor = StreamCursor::new(buffer.clone(), total.unwrap_or(u64::MAX));
        let mut builder = Decoder::builder().with_data(cursor);
        match total {
            Some(t) => builder = builder.with_byte_len(t),
            None => builder = builder.with_seekable(false),
        }
        let Ok(decoder) = builder.build() else {
            eprintln!("audio: online restart-at-zero failed (decode error)");
            return;
        };
        // Refresh the abort handle BEFORE borrowing the player for stop/
        // append: the new handle guards the same buffer the fresh decoder
        // reads, and the old decode chain is ended by player.stop().
        self.stream_abort = Some(StreamAbortHandle::new(buffer.clone()));
        if let Some(player) = self.live_player() {
            player.stop();
            player.append(decoder);
            if was_playing {
                player.play();
            } else {
                player.pause();
            }
        } else {
            // Simulated backend: just reset the sim position.
            self.sim_position = Duration::ZERO;
        }
    }

    /// Rebuild the active online stream over its shared buffer and append
    /// it to the sink, seeking to `target` (skipped for a seek-to-start,
    /// where a fresh cursor already begins at byte 0). Preserves the
    /// current play/pause transport and the active format metadata.
    fn restart_online_stream(
        &mut self,
        player: &std::sync::Arc<Player>,
        target: Duration,
    ) {
        let Some(abort) = self.stream_abort.clone() else {
            return;
        };
        let buffer = abort.buffer();
        let total = buffer.final_len().map(|n| n as u64);
        let cursor = StreamCursor::new(buffer.clone(), total.unwrap_or(u64::MAX));
        let mut builder = Decoder::builder().with_data(cursor);
        match total {
            Some(t) => builder = builder.with_byte_len(t),
            None => builder = builder.with_seekable(false),
        }
        let Ok(decoder) = builder.build() else {
            eprintln!("audio: online stream restart failed (decode error)");
            return;
        };
        // The old decode chain is ended by player.stop(); abort its reads
        // so a network-stalled cursor cannot keep that thread alive.
        let was_playing = self
            .live_player()
            .map(|p| !p.is_paused())
            .unwrap_or(self.transport == Transport::Playing);
        self.stream_abort = Some(StreamAbortHandle::new(buffer.clone()));
        player.stop();
        player.append(decoder);
        if !target.is_zero() {
            if player.try_seek(target).is_err() {
                let cursor2 = StreamCursor::new(buffer.clone(), total.unwrap_or(u64::MAX));
                let mut b2 = Decoder::builder().with_data(cursor2);
                match total {
                    Some(t) => b2 = b2.with_byte_len(t),
                    None => b2 = b2.with_seekable(false),
                }
                if let Ok(dec2) = b2.build() {
                    player.stop();
                    player.append(dec2.skip_duration(target));
                }
            }
        }
        if was_playing {
            player.play();
        } else {
            player.pause();
        }
        // Fresh append + re-seek: re-arm the grace window so the restart
        // gap can't read as end-of-track.
        self.last_seek_at = Some(Instant::now());
    }

    /// Seek relative to the current position by `delta_secs` (negative =
    /// backward), clamped to [0, duration]. Works for local files via the
    /// decoder's try_seek and for online HTTP-range streams the same way;
    /// falls back to the simulated position reset when no live decoder is
    /// available. No-op when nothing is loaded.
    pub fn seek_seconds(&mut self, delta_secs: f64) {
        if self.duration.is_zero() {
            return;
        }
        let current = self.position().as_secs_f64();
        let target = (current + delta_secs)
            .clamp(0.0, self.duration.as_secs_f64());
        let target = self.clamp_to_buffered(Duration::from_secs_f64(target));
        // Same end-detection grace window as seek(): the re-buffer gap
        // after a jump must not read as end-of-track.
        self.last_seek_at = Some(Instant::now());
        match &self.backend {
            Backend::Live { player, .. } if self.source != PlaybackSource::Demo => {
                if let Err(err) = player.try_seek(target) {
                    eprintln!("audio: relative seek failed ({err})");
                }
            }
            _ => {
                self.sim_position = target;
            }
        }
    }

    /// Elapsed playback position.
    pub fn position(&self) -> Duration {
        match &self.backend {
            Backend::Live { player, .. } if self.source != PlaybackSource::Demo => {
                if self.transport == Transport::Stopped {
                    Duration::ZERO
                } else {
                    player.get_pos()
                }
            }
            _ => self.sim_position,
        }
    }

    /// Lock-free UI telemetry snapshot for the stats overlay: (position,
    /// duration, playing, buffered bytes). Plain atomic-free shim over the
    /// proven v3.1.0 accessors — the buffered read uses `try_lock` so the
    /// UI never contends with the stream pump thread.
    pub fn ui_telemetry(&self) -> (Duration, Duration, bool, u64) {
        let pos = self.position();
        let dur = self.duration;
        let playing = self.transport == Transport::Playing;
        let buffered = match &self.stream_abort {
            Some(a) => a.buffer().buffered_len_try() as u64,
            None => 0,
        };
        (pos, dur, playing, buffered)
    }

    /// True while the end-detection grace window is still open: a seek (or
    /// a still-dragging seek bar) can transiently empty the sink or reset
    /// the position to 0 while the decoder re-buffers, and that state must
    /// never read as "track ended". The window covers the decode/re-buffer
    /// gap; real end-of-track still fires once playback continues past it.
    fn seek_grace_active(&self) -> bool {
        self.last_seek_at
            .map(|t| t.elapsed() < Duration::from_millis(1500))
            .unwrap_or(false)
    }

    /// Advance simulated playback and detect track end for auto-advance.
    /// Returns `true` when the current track just finished. Paused tracks
    /// never tick, so a pause can never be mistaken for track end.
    pub fn tick(&mut self) -> bool {
        if self.transport != Transport::Playing {
            return false;
        }
        if self.seek_grace_active() {
            // Inside the post-seek grace window: never report end-of-track.
            // (A seek that transiently empties the sink — especially
            // seek-to-0:00 — must not skip to the next track.)
            return false;
        }
        // LIVE radio never "finishes": a mid-song network stall or decoder
        // hiccup empties the sink but must not tear down playback or skip
        // to a queue that doesn't exist. Reconnection (fresh tune-in) is
        // the only recovery path, handled by the UI.
        if self.is_live_stream {
            return false;
        }
        match &self.backend {
            Backend::Live { player, .. } if self.source != PlaybackSource::Demo => {
                let pos = player.get_pos();
                // Latch "samples have actually played" only when the sink
                // holds audio AND the reported position has actually moved
                // past 0:00. Every load path (play_file / play_audio_stream /
                // stop) resets the flag, so the latch is always per-track.
                if !player.empty() && pos > Duration::ZERO {
                    self.has_started_playback = true;
                }
                // Before any sample has queued AND advanced the clock (e.g.
                // an online stream still in its "starting…" buffering phase,
                // or a decoder still spinning up), an empty sink is the
                // NORMAL state — never end-of-track. Without this, tick()
                // returns true on the first frames and the queue
                // chain-skips track after track.
                if !self.has_started_playback {
                    // A stream that downloaded completely but never decoded
                    // a single sample (corrupt container / codec error) ends
                    // here: surface the failure instead of silently moving
                    // on — the caller shows the error banner.
                    let streamed = self.source == PlaybackSource::OnlineBytes;
                    if streamed && player.empty() && self.stream_finished() {
                        eprintln!(
                            "audio: stream finished but never decoded audio (decode failure)"
                        );
                        self.stream_premature_end = true;
                    }
                    return false;
                }
                // Near-start guard: a real track (>= 5s) can never have
                // FINISHED while the reported position is still under 2s —
                // this state is always a seek-to-start / decoder restart
                // transient (empty sink, position 0), never end-of-track.
                // Without this, seek-to-0:00 skips to the next song.
                let near_zero = self.duration >= Duration::from_secs(5)
                    && pos < Duration::from_secs(2);
                if near_zero {
                    return false;
                }
                // Online streams: an empty sink only means "finished" when
                // playback is within the last few seconds of the track — a
                // mid-track buffer underrun (network stall) also empties the
                // sink while the position is far short of `duration`, and
                // must be treated as a stall, not a finish.
                let streamed = self.source == PlaybackSource::OnlineBytes;
                let stream_ended = streamed && self.stream_finished();
                let near_end = !streamed || self.duration.is_zero()
                    || pos >= self.duration.saturating_sub(Duration::from_secs(3));
                // Premature-skip guard: a mid-stream decode/read error makes
                // rodio's iterator return None, emptying the sink while the
                // position is far short of the expected duration. That is a
                // failure, not a finished track — flag it so the caller
                // surfaces an error instead of silently auto-advancing.
                if streamed
                    && player.empty()
                    && !stream_ended
                    && !self.duration.is_zero()
                    && pos + Duration::from_secs(10) < self.duration
                {
                    eprintln!(
                        "audio: stream ended prematurely at {pos:?} of {:?} (decode/read error)",
                        self.duration
                    );
                    self.stream_premature_end = true;
                }
                // Sink exhausted within the final seconds of a known
                // duration: the track is done. No exact `pos >= duration`
                // requirement — metadata durations can overshoot the real
                // audio by a second or so, and requiring it strands the
                // player in a permanent stall. Every clause requires BOTH
                // an empty sink AND a position far from 0:00 — an empty
                // sink alone (just-finished buffering, decoder restart,
                // download that never decoded) can NEVER auto-advance.
                // Device switch in flight: the new sink is empty by
                // definition until the caller re-resolves and re-dispatches
                // the stream — an empty sink here is NOT end-of-track.
                let switching = self.pending_online_resume.is_some();
                if !switching && player.empty() && near_end && !self.duration.is_zero() {
                    self.transport = Transport::Stopped;
                    return true;
                }
                // The download finished but the sink emptied far short of
                // the expected duration (and the near_end / premature-end
                // guards above didn't classify it): that is a truncated /
                // failed decode, not a finished track. Flag it so the
                // caller surfaces an error instead of silently advancing.
                if !switching
                    && streamed
                    && player.empty()
                    && stream_ended
                    && !self.duration.is_zero()
                {
                    eprintln!(
                        "audio: stream ended prematurely at {pos:?} of {:?} (download finished, decode incomplete)",
                        self.duration
                    );
                    self.stream_premature_end = true;
                }
                false
            }
            _ => {
                let now = Instant::now();
                if let Some(last) = self.last_tick {
                    let elapsed = now - last;
                    self.sim_position = (self.sim_position + elapsed).min(self.duration);
                }
                self.last_tick = Some(now);
                if !self.duration.is_zero() && self.sim_position >= self.duration {
                    self.transport = Transport::Stopped;
                    self.sim_position = self.duration;
                    return true;
                }
                false
            }
        }
    }

}

pub fn format_duration(d: Duration) -> String {
    let total = d.as_secs();
    format!("{}:{:02}", total / 60, total % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_then_resume_keeps_transport_and_position() {
        let mut player = AudioPlayer::new();
        // Simulated backend always available; 3-minute track.
        player.play_simulated(Duration::from_secs(180));
        assert_eq!(player.transport, Transport::Playing);
        std::thread::sleep(Duration::from_millis(120));
        let pos_before = player.position();
        player.pause();
        assert_eq!(player.transport, Transport::Paused);
        let pos_paused = player.position();
        std::thread::sleep(Duration::from_millis(120));
        // Position frozen while paused.
        assert_eq!(player.position(), pos_paused);
        // tick() must not report track end while paused.
        assert!(!player.tick());
        player.play();
        assert_eq!(player.transport, Transport::Playing);
        // Resume continues from the paused timestamp (±100ms), no restart.
        std::thread::sleep(Duration::from_millis(120));
        let resumed = player.position();
        assert!(resumed >= pos_before, "resume must not restart the track");
        assert!(resumed < Duration::from_secs(5), "resume stays near pause point");
    }

    #[test]
    fn tick_never_fires_end_when_paused() {
        let mut player = AudioPlayer::new();
        player.play_simulated(Duration::from_secs(2));
        // Fast-forward the simulation to the very end, then pause.
        player.sim_position = Duration::from_secs(2);
        player.pause();
        assert!(!player.tick(), "paused track must not auto-advance");
        assert_eq!(player.transport, Transport::Paused);
    }

    #[test]
    fn stream_cursor_reads_progressive_chunks() {
        let buffer = Arc::new(StreamBuffer::new());
        let mut cursor = StreamCursor::new(buffer.clone(), 8);
        // Downloader pushes data piecewise; reads return what's available.
        buffer.push(vec![1, 2, 3]);
        buffer.finish();
        let mut out = [0u8; 8];
        let n = cursor.read(&mut out).unwrap();
        assert_eq!(n, 3);
        assert_eq!(&out[..n], &[1, 2, 3]);
        // EOF at end of the (finished, shorter) buffer.
        assert_eq!(cursor.read(&mut out).unwrap(), 0);
    }

    #[test]
    fn stream_cursor_seek_then_read() {
        let buffer = Arc::new(StreamBuffer::new());
        let data: Vec<u8> = (0u8..=15).collect();
        buffer.push(data.clone());
        buffer.finish();
        let mut cursor = StreamCursor::new(buffer, 16);
        cursor.seek(SeekFrom::Start(4)).unwrap();
        let mut out = [0u8; 4];
        cursor.read_exact(&mut out).unwrap();
        assert_eq!(out, [4, 5, 6, 7]);
        // Relative and end-relative seeks stay in bounds.
        cursor.seek(SeekFrom::Current(-2)).unwrap();
        assert_eq!(cursor.stream_position().unwrap(), 6);
        cursor.seek(SeekFrom::End(-1)).unwrap();
        let n = cursor.read(&mut out).unwrap();
        assert_eq!(n, 1);
        assert_eq!(out[0], 15);
    }

    #[test]
    fn stream_abort_unblocks_waiting_reader() {
        let buffer = Arc::new(StreamBuffer::new());
        let abort = StreamAbortHandle::new(buffer.clone());
        let reader = std::thread::spawn(move || {
            let mut cursor = StreamCursor::new(buffer, 1024);
            let mut out = [0u8; 8];
            // Blocks (no data yet) until abort() wakes it with EOF.
            cursor.read(&mut out).unwrap()
        });
        std::thread::sleep(Duration::from_millis(50));
        abort.abort();
        assert_eq!(reader.join().unwrap(), 0, "aborted read returns EOF");
    }

    #[test]
    fn probe_limit_counts_delivered_bytes_not_requested() {
        let buffer = Arc::new(StreamBuffer::new());
        // Just over the 2 MB limit in one byte's worth of slack.
        let total = STREAM_PROBE_LIMIT + 2;
        let data: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        buffer.push(data.clone());
        buffer.finish();
        let mut cursor = StreamCursor::new(buffer.clone(), total);
        // Huge request buffer: with the old request-size accounting this
        // would trip instantly; actual delivered bytes are what count.
        let mut out = vec![0u8; 4 * 1024 * 1024];
        let mut total_read = 0u64;
        loop {
            match cursor.read(&mut out) {
                Ok(0) => break,
                Ok(n) => total_read += n as u64,
                Err(e) => {
                    // Probe limit hit: only valid if we read the full 2 MB
                    // (chunk-aligned reads trip on the read that crosses).
                    assert!(
                        total_read >= STREAM_PROBE_LIMIT,
                        "abort must come after the limit, at {total_read}"
                    );
                    assert!(e.to_string().contains("probe exceeded limit"));
                    return;
                }
            }
        }
        // If we never tripped, the finish_probe-less buffer must still have
        // aborted once reads passed the limit — reaching EOF here means the
        // limit logic failed.
        panic!("probe limit never fired (read {total_read} bytes)");
    }

    #[test]
    fn finish_probe_disarms_probe_limit() {
        let buffer = Arc::new(StreamBuffer::new());
        let data: Vec<u8> = (0..STREAM_PROBE_LIMIT + 4096).map(|i| (i % 251) as u8).collect();
        buffer.push(data.clone());
        buffer.finish();
        let len = data.len() as u64;
        let mut cursor = StreamCursor::new(buffer.clone(), len);
        buffer.finish_probe();
        let mut out = [0u8; 8192];
        let mut total_read = 0u64;
        while total_read < data.len() as u64 {
            let n = cursor.read(&mut out).unwrap();
            assert!(n > 0, "read must deliver data before EOF");
            total_read += n as u64;
        }
        assert_eq!(total_read, data.len() as u64);
    }
}

/// Shared rodio Source wrapper for live-radio so switching audio output
/// devices can re-attach the active decoder to the new sink without
/// re-connecting HTTP or re-buffering.
pub struct SharedLiveSource(
    pub std::sync::Arc<std::sync::Mutex<Box<dyn rodio::Source<Item = f32> + Send>>>,
);

impl Iterator for SharedLiveSource {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        let sample = self.0.lock().ok()?.next()?;
        // Radio-only loudness boost (~+5.3 dB): radio broadcasts sit well
        // below music-stream loudness. A soft limiter above ±0.85 keeps
        // loud ads/DJs from harsh digital clipping — the curve eases into
        // ±1.0 instead of hard-clamping. Regular songs never pass through
        // here (this wrapper only carries live radio streams).
        let boosted = sample * 1.85;
        let out = if boosted.abs() <= 0.85 {
            boosted
        } else {
            boosted.signum() * (0.85 + 0.15 * ((boosted.abs() - 0.85) / 0.15).tanh())
        };
        Some(out)
    }
}

impl rodio::Source for SharedLiveSource {
    fn current_span_len(&self) -> Option<usize> {
        self.0.lock().ok()?.current_span_len()
    }
    fn channels(&self) -> std::num::NonZero<u16> {
        self.0
            .lock()
            .map(|g| g.channels())
            .unwrap_or_else(|_| std::num::NonZero::new(2).unwrap())
    }
    fn sample_rate(&self) -> std::num::NonZero<u32> {
        self.0
            .lock()
            .map(|g| g.sample_rate())
            .unwrap_or_else(|_| std::num::NonZero::new(44100).unwrap())
    }
    fn total_duration(&self) -> Option<std::time::Duration> {
        self.0.lock().ok()?.total_duration()
    }
}
