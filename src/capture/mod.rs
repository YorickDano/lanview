pub mod supervisor;
#[cfg(windows)]
pub mod windows;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;

use crate::protocol::MonitorInfo;

/// Phase-locked frame pacer that avoids VSync beat-frequency drops on 60/144 Hz displays
/// while preventing catch-up bursts after static pauses.
#[derive(Debug, Clone, Copy, Default)]
pub struct FramePacer {
    next_emit: Option<Instant>,
}

impl FramePacer {
    pub fn new() -> Self {
        Self { next_emit: None }
    }

    pub fn should_accept(&self, now: Instant, interval: Duration, force: bool) -> bool {
        if force {
            return true;
        }
        let Some(next) = self.next_emit else {
            return true;
        };
        let tol = (interval / 8).min(Duration::from_millis(2));
        now + tol >= next
    }

    pub fn mark_emitted(&mut self, now: Instant, interval: Duration) {
        let next = match self.next_emit {
            Some(prev) => {
                let advanced = prev + interval;
                // Re-anchor if more than one interval behind (e.g. after static screen) to avoid bursts.
                if advanced + interval < now {
                    now + interval
                } else {
                    advanced
                }
            }
            None => now + interval,
        };
        self.next_emit = Some(next);
    }

    pub fn reset(&mut self) {
        self.next_emit = None;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureTarget {
    Monitor(usize),
    Window(String),
}

#[derive(Debug, Clone)]
pub struct CaptureSessionConfig {
    pub target: CaptureTarget,
    pub with_cursor: bool,
    pub min_update_interval_ms: Option<u64>,
}

pub struct RawFrameRef<'a> {
    pub width: u32,
    pub height: u32,
    pub bgra: &'a [u8],
    pub timestamp_ms: u64,
    pub captured_at: Instant,
    pub copy_us: u64,
}

/// Active OS capture handle; dropping or calling `stop()` tears down the OS session immediately
/// (releasing GPU resources and hiding the OS capture border even on a static screen).
pub trait CaptureHandle: Send {
    fn is_finished(&self) -> bool;
    fn stop(self: Box<Self>) -> Result<()>;
}

/// Trait seam for platform screen capture backends (MVP: Windows Graphics Capture;
/// future: Linux PipeWire / macOS ScreenCaptureKit).
pub trait ScreenCapturer: Send + Sync {
    fn enumerate_monitors(&self) -> Result<Vec<MonitorInfo>>;

    fn start_capture(
        &self,
        config: CaptureSessionConfig,
        stop_flag: Arc<AtomicBool>,
        should_capture: Option<Box<dyn FnMut(Instant) -> bool + Send>>,
        on_frame: Box<dyn FnMut(RawFrameRef<'_>) + Send>,
        on_closed: Box<dyn FnOnce() + Send>,
    ) -> Result<Box<dyn CaptureHandle>>;
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(windows)]
pub fn default_capturer() -> Box<dyn ScreenCapturer> {
    Box::new(windows::WindowsCapturer)
}

#[cfg(not(windows))]
pub fn default_capturer() -> Box<dyn ScreenCapturer> {
    unimplemented!("lanview MVP only supports Windows Graphics Capture")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_pacer_does_not_drop_60hz_vsync_jitter() {
        let mut pacer = FramePacer::new();
        let interval = Duration::from_nanos(1_000_000_000 / 60);
        let t0 = Instant::now();
        let offsets_us = [
            0u64, 16_300, 33_100, 49_600, 66_400, 83_000, 99_700, 116_300, 133_200, 149_800,
        ];
        let mut accepted = 0usize;
        for &us in &offsets_us {
            let now = t0 + Duration::from_micros(us);
            if pacer.should_accept(now, interval, false) {
                pacer.mark_emitted(now, interval);
                accepted += 1;
            }
        }
        assert_eq!(accepted, offsets_us.len());
    }

    #[test]
    fn frame_pacer_hits_60fps_average_on_144hz_display() {
        let mut pacer = FramePacer::new();
        let interval = Duration::from_nanos(1_000_000_000 / 60);
        let t0 = Instant::now();
        let mut accepted = 0usize;
        for tick in 0..144u64 {
            let now = t0 + Duration::from_nanos(tick * 6_944_444);
            if pacer.should_accept(now, interval, false) {
                pacer.mark_emitted(now, interval);
                accepted += 1;
            }
        }
        assert!(
            (58..=62).contains(&accepted),
            "expected ~60 fps from 144Hz ticks, got {accepted}"
        );
    }

    #[test]
    fn frame_pacer_hits_exact_30fps_on_60hz_display() {
        let mut pacer = FramePacer::new();
        let interval = Duration::from_nanos(1_000_000_000 / 30);
        let t0 = Instant::now();
        let mut accepted = 0usize;
        for tick in 0..60u64 {
            // Alternating -0.4ms / +0.4ms jitter around 16.67ms
            let jitter_us = if tick % 2 == 1 { 0 } else { 400 };
            let now = t0 + Duration::from_nanos(tick * 16_666_667) - Duration::from_micros(jitter_us);
            if pacer.should_accept(now, interval, false) {
                pacer.mark_emitted(now, interval);
                accepted += 1;
            }
        }
        assert!(
            (29..=31).contains(&accepted),
            "expected ~30 fps from 60Hz ticks, got {accepted}"
        );
    }
}
