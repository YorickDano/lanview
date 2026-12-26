pub mod supervisor;
#[cfg(windows)]
pub mod windows;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;

use crate::protocol::MonitorInfo;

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
