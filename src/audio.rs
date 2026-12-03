//! Audio playback state machine. The actual audio backend (pure-Rust decoding
//! + output) is not wired up yet; this tracks transport state so the UI can
//! display and drive it.

use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq)]
pub enum Transport {
    Stopped,
    Playing,
    Paused,
}

pub struct AudioPlayer {
    pub transport: Transport,
    pub position: Duration,
    pub duration: Duration,
    pub volume: f32,
    pub muted: bool,
    last_tick: Option<Instant>,
}

impl Default for AudioPlayer {
    fn default() -> Self {
        Self {
            transport: Transport::Stopped,
            position: Duration::ZERO,
            duration: Duration::ZERO,
            volume: 0.8,
            muted: false,
            last_tick: None,
        }
    }
}

impl AudioPlayer {
    pub fn load(&mut self, duration_secs: u32) {
        self.transport = Transport::Stopped;
        self.position = Duration::ZERO;
        self.duration = Duration::from_secs(u64::from(duration_secs));
        self.last_tick = None;
    }

    pub fn play(&mut self) {
        if self.transport != Transport::Playing {
            self.transport = Transport::Playing;
            self.last_tick = Some(Instant::now());
        }
    }

    pub fn pause(&mut self) {
        if self.transport == Transport::Playing {
            self.transport = Transport::Paused;
            self.last_tick = None;
        }
    }

    /// Reset transport to the start of the loaded track.
    #[allow(dead_code)]
    pub fn stop(&mut self) {
        self.transport = Transport::Stopped;
        self.position = Duration::ZERO;
        self.last_tick = None;
    }

    pub fn seek(&mut self, fraction: f32) {
        if !self.duration.is_zero() {
            self.position = self.duration.mul_f64(fraction.clamp(0.0, 1.0) as f64);
        }
    }

    /// Advance playback position based on wall-clock time. Call each frame.
    pub fn tick(&mut self) {
        if self.transport != Transport::Playing {
            return;
        }
        let now = Instant::now();
        if let Some(last) = self.last_tick {
            let elapsed = now - last;
            self.position = (self.position + elapsed).min(self.duration);            if self.position >= self.duration {
                self.transport = Transport::Stopped;
            }
        }
        self.last_tick = Some(now);
    }

    pub fn position_fraction(&self) -> f32 {
        if self.duration.is_zero() {
            0.0
        } else {
            self.position.as_secs_f32() / self.duration.as_secs_f32()
        }
    }
}

pub fn format_duration(d: Duration) -> String {
    let total = d.as_secs();
    format!("{}:{:02}", total / 60, total % 60)
}
