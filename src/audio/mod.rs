pub mod opus;
pub mod supervisor;
#[cfg(windows)]
pub mod windows;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use anyhow::Result;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
/// 20 ms frame at 48 kHz = 960 samples per channel.
pub const FRAME_SAMPLES: usize = 960;
/// Interleaved f32 samples per 20 ms stereo frame.
pub const INTERLEAVED_FRAME_LEN: usize = FRAME_SAMPLES * (CHANNELS as usize);

#[derive(Debug, Clone)]
pub struct AudioConfig {
    pub bitrate_kbps: u32,
    pub device_filter: Option<String>,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            bitrate_kbps: 96,
            device_filter: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone)]
pub struct OpusPacket {
    pub captured_at: Instant,
    pub samples: u32,
    /// True on the first packet after silence, pause, or device switch so WebRTC re-anchors RTP timestamps.
    pub is_resume: bool,
    pub data: Arc<[u8]>,
}

#[derive(Debug, Clone, Copy)]
pub enum AudioChunk<'a> {
    /// Interleaved stereo f32 PCM at 48 kHz.
    Samples(&'a [f32]),
    /// Explicit silent buffer reported by WASAPI (`AUDCLNT_BUFFERFLAGS_SILENT`).
    Silent { frames: usize },
    /// 20 ms wait timeout with no loopback packets (Windows plays no audio).
    IdleTick,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureStopReason {
    Stopped,
    DeviceChanged,
}

pub trait AudioCapturer: Send + Sync {
    fn enumerate_devices(&self) -> Result<Vec<AudioDeviceInfo>>;

    fn run_capture(
        &self,
        device_filter: Option<&str>,
        stop_flag: Arc<AtomicBool>,
        on_chunk: &mut dyn FnMut(AudioChunk<'_>),
    ) -> Result<CaptureStopReason>;
}

pub fn default_audio_capturer() -> Box<dyn AudioCapturer> {
    #[cfg(windows)]
    {
        Box::new(windows::WindowsAudioCapturer)
    }
    #[cfg(not(windows))]
    {
        Box::new(UnsupportedAudioCapturer)
    }
}

#[cfg(not(windows))]
struct UnsupportedAudioCapturer;

#[cfg(not(windows))]
impl AudioCapturer for UnsupportedAudioCapturer {
    fn enumerate_devices(&self) -> Result<Vec<AudioDeviceInfo>> {
        Ok(Vec::new())
    }

    fn run_capture(
        &self,
        _device_filter: Option<&str>,
        _stop_flag: Arc<AtomicBool>,
        _on_chunk: &mut dyn FnMut(AudioChunk<'_>),
    ) -> Result<CaptureStopReason> {
        anyhow::bail!("System audio loopback capture is only supported on Windows")
    }
}
