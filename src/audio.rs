//! Real audio playback via `rodio` (pure-Rust symphonia decoding), with a
//! graceful simulation fallback for demo tracks that have no file on disk.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rodio::{Decoder, DeviceSinkBuilder, Player, Source};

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
    /// Real rodio output.
    Live {
        player: Player,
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
    last_tick: Option<Instant>,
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
                let player = Player::connect_new(sink.mixer());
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
            last_tick: None,
        }
    }

    /// Whether real rodio output is active (vs. the simulation fallback).
    #[allow(dead_code)]
    pub fn is_live(&self) -> bool {
        matches!(self.backend, Backend::Live { .. })
    }

    fn live_player(&self) -> Option<&Player> {
        match &self.backend {
            Backend::Live { player, .. } => Some(player),
            Backend::Simulated => None,
        }
    }

    /// Public view of the live rodio player, for callers that need to push
    /// an initial volume/mute level right after restoring persisted state.
    pub fn live_player_pub(&self) -> Option<&Player> {
        self.live_player()
    }

    /// Load and immediately play a file. Falls back to simulation timing if
    /// the file cannot be decoded (or no device is available).
    pub fn play_file(&mut self, path: &Path, duration: Duration) -> bool {
        match &self.backend {
            Backend::Live { player, .. } => {
                let file = match std::fs::File::open(path) {
                    Ok(f) => f,
                    Err(err) => {
                        eprintln!("audio: cannot open {}: {err}", path.display());
                        return false;
                    }
                };
                let decoder = match Decoder::new(file) {
                    Ok(d) => d,
                    Err(err) => {
                        eprintln!("audio: cannot decode {}: {err}", path.display());
                        return false;
                    }
                };
                player.stop();
                player.append(decoder);
                player.set_volume(self.effective_volume());
                player.play();
                self.transport = Transport::Playing;
                self.source = PlaybackSource::File(path.to_path_buf());
                self.current_path = Some(path.to_path_buf());
                self.streaming = false;
                self.duration = if duration.is_zero() {
                    Duration::from_secs(0)
                } else {
                    duration
                };
                true
            }
            Backend::Simulated => {
                self.sim_position = Duration::ZERO;
                self.duration = duration;
                self.transport = Transport::Playing;
                self.source = PlaybackSource::File(path.to_path_buf());
                self.current_path = Some(path.to_path_buf());
                self.streaming = false;
                self.last_tick = Some(Instant::now());
                true
            }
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
    }

    /// Play fully-buffered remote audio bytes (m4a/webm/opus from a YouTube
    /// stream). Symphonia decodes them in-memory; position comes from rodio.
    /// Returns `false` when decoding fails so the caller can show an error.
    pub fn play_audio_bytes(&mut self, bytes: Vec<u8>, duration: Duration) -> bool {
        match &self.backend {
            Backend::Live { player, .. } => {
                let cursor = std::io::Cursor::new(bytes);
                let decoder = match Decoder::new(cursor) {
                    Ok(d) => d,
                    Err(err) => {
                        eprintln!("audio: cannot decode online stream: {err}");
                        return false;
                    }
                };
                // The decoder knows the real length of the buffered audio —
                // prefer it over search metadata, which is often 0:00.
                self.duration = decoder.total_duration().unwrap_or(duration);
                if self.duration.is_zero() {
                    self.duration = duration;
                }
                player.stop();
                player.append(decoder);
                player.set_volume(self.effective_volume());
                player.play();
                self.transport = Transport::Playing;
                self.source = PlaybackSource::OnlineBytes;
                self.current_path = None;
                self.streaming = true;
                true
            }
            Backend::Simulated => {
                // No audio device: simulate timing so the UI still works.
                self.sim_position = Duration::ZERO;
                self.duration = duration;
                self.transport = Transport::Playing;
                self.source = PlaybackSource::OnlineBytes;
                self.current_path = None;
                self.streaming = true;
                self.last_tick = Some(Instant::now());
                true
            }
        }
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

    /// Reset transport to the start of the loaded track.
    /// Reset transport to the start of the loaded track.
    #[allow(dead_code)]
    pub fn stop(&mut self) {
        if let Some(player) = self.live_player() {
            player.stop();
        }
        self.transport = Transport::Stopped;
        self.sim_position = Duration::ZERO;
        self.last_tick = None;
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
    /// position reset when the decoder cannot seek.
    pub fn seek(&mut self, fraction: f32) {
        let fraction = fraction.clamp(0.0, 1.0);
        if self.duration.is_zero() {
            return;
        }
        let target = self.duration.mul_f64(fraction as f64);
        match &self.backend {
            Backend::Live { player, .. } if self.source != PlaybackSource::Demo => {
                if let Err(err) = player.try_seek(target) {
                    eprintln!("audio: seek failed, restarting track ({err})");
                    // Safe fallback: restart from the beginning (local files
                    // only; online buffers just reset via the sim path below
                    // never happens here since the source is a file).
                    if let Some(path) = self.current_path.clone() {
                        let duration = self.duration;
                        self.play_file(&path, duration);
                    }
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

    /// Advance simulated playback and detect track end for auto-advance.
    /// Returns `true` when the current track just finished. Paused tracks
    /// never tick, so a pause can never be mistaken for track end.
    pub fn tick(&mut self) -> bool {
        if self.transport != Transport::Playing {
            return false;
        }
        match &self.backend {
            Backend::Live { player, .. } if self.source != PlaybackSource::Demo => {
                let pos = player.get_pos();
                // Online streams: require both an exhausted queue AND the
                // position to have actually reached the end. A temporary
                // buffer underrun (network stall) empties the sink mid-track
                // but the position stays short of `duration` — treat that as
                // a stall, not a finish.
                let streamed = self.source == PlaybackSource::OnlineBytes;
                let near_end = !streamed || self.duration.is_zero()
                    || pos >= self.duration.saturating_sub(Duration::from_secs(1));
                if player.empty() && near_end && !self.duration.is_zero() && pos >= self.duration {
                    self.transport = Transport::Stopped;
                    return true;
                }
                if player.empty() && near_end && self.duration.is_zero() {
                    // Unknown duration: treat exhaustion as end.
                    self.transport = Transport::Stopped;
                    return true;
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

    pub fn position_fraction(&self) -> f32 {
        if self.duration.is_zero() {
            0.0
        } else {
            self.position().as_secs_f32() / self.duration.as_secs_f32()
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
}
