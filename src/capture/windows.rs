use std::collections::HashMap;
use std::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use tracing::warn;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::core::BOOL;
use windows_capture::capture::{CaptureControl, Context as CaptureContext, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

use crate::capture::{
    CaptureHandle, CaptureSessionConfig, CaptureTarget, RawFrameRef, ScreenCapturer, now_unix_ms,
};
use crate::protocol::{MonitorInfo, MonitorRect};

pub struct WindowsCapturer;

struct HandlerFlags {
    stop_flag: Arc<AtomicBool>,
    on_frame: Box<dyn FnMut(RawFrameRef<'_>) + Send>,
    on_closed: Option<Box<dyn FnOnce() + Send>>,
}

struct WgcHandler {
    stop_flag: Arc<AtomicBool>,
    on_frame: Box<dyn FnMut(RawFrameRef<'_>) + Send>,
    on_closed: Option<Box<dyn FnOnce() + Send>>,
    raw_bgra: Vec<u8>,
}

impl GraphicsCaptureApiHandler for WgcHandler {
    type Flags = HandlerFlags;
    type Error = anyhow::Error;

    fn new(ctx: CaptureContext<Self::Flags>) -> Result<Self, Self::Error> {
        let flags = ctx.flags;
        Ok(Self {
            stop_flag: flags.stop_flag,
            on_frame: flags.on_frame,
            on_closed: flags.on_closed,
            raw_bgra: Vec::new(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self.stop_flag.load(Ordering::Relaxed) {
            capture_control.stop();
            return Ok(());
        }

        let fb = match frame.buffer() {
            Ok(fb) => fb,
            Err(err) => {
                warn!("WGC frame buffer error (skipping frame): {err}");
                return Ok(());
            }
        };

        let width = fb.width();
        let height = fb.height();
        if width == 0 || height == 0 {
            // Minimized window, UAC prompt, or transient empty surface
            return Ok(());
        }

        let bgra = fb.as_nopadding_buffer(&mut self.raw_bgra);
        let expected = (width as usize).saturating_mul(height as usize).saturating_mul(4);
        if bgra.len() != expected {
            return Ok(());
        }

        (self.on_frame)(RawFrameRef {
            width,
            height,
            bgra,
            timestamp_ms: now_unix_ms(),
        });

        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        if let Some(cb) = self.on_closed.take() {
            cb();
        }
        Ok(())
    }
}

struct WgcHandle {
    control: CaptureControl<WgcHandler, anyhow::Error>,
    stop_flag: Arc<AtomicBool>,
}

impl CaptureHandle for WgcHandle {
    fn is_finished(&self) -> bool {
        self.control.is_finished()
    }

    fn stop(self: Box<Self>) -> Result<()> {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.control.stop().map_err(|e| anyhow!("failed to stop WGC session: {e}"))?;
        Ok(())
    }
}

fn find_monitor(index: usize) -> Result<Monitor> {
    let monitors = Monitor::enumerate().context("failed to enumerate Windows monitors")?;
    if monitors.is_empty() {
        return Err(anyhow!("no active monitors detected"));
    }
    if let Some(m) = monitors.into_iter().nth(index) {
        return Ok(m);
    }
    warn!("requested monitor index {index} unavailable; falling back to primary monitor");
    Monitor::primary().context("failed to open primary monitor")
}

fn find_window_by_substring(needle: &str) -> Result<Window> {
    let needle_lower = needle.to_lowercase();
    let windows = Window::enumerate().context("failed to enumerate Windows top-level windows")?;
    for win in windows {
        if !win.is_valid() {
            continue;
        }
        if let Ok(title) = win.title()
            && title.to_lowercase().contains(&needle_lower)
        {
            return Ok(win);
        }
    }
    Err(anyhow!("no visible window found with title containing \"{needle}\""))
}

fn query_monitor_rects() -> HashMap<String, MonitorRect> {
    unsafe extern "system" fn enum_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let map = unsafe { &mut *(data.0 as *mut HashMap<String, MonitorRect>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        let ok = unsafe {
            GetMonitorInfoW(hmon, (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>())
                .as_bool()
        };
        if ok {
            let end = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let name = String::from_utf16_lossy(&info.szDevice[..end]);
            let r = info.monitorInfo.rcMonitor;
            map.insert(
                name,
                MonitorRect {
                    left: r.left,
                    top: r.top,
                    right: r.right,
                    bottom: r.bottom,
                },
            );
        }
        BOOL(1)
    }

    let mut rects: HashMap<String, MonitorRect> = HashMap::new();
    let ptr = (&mut rects as *mut HashMap<String, MonitorRect>) as isize;
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(enum_proc), LPARAM(ptr));
    }
    rects
}

impl ScreenCapturer for WindowsCapturer {
    fn enumerate_monitors(&self) -> Result<Vec<MonitorInfo>> {
        let primary_device = Monitor::primary()
            .ok()
            .and_then(|m| m.device_name().ok());
        let rect_by_device = query_monitor_rects();

        let monitors = Monitor::enumerate().context("failed to enumerate monitors")?;
        let mut out = Vec::with_capacity(monitors.len());

        for (id, m) in monitors.into_iter().enumerate() {
            let dev_name = m.device_name().unwrap_or_default();
            let rect = rect_by_device.get(&dev_name).copied();
            let width = rect
                .map(|r| r.width() as u32)
                .filter(|&w| w > 0)
                .unwrap_or_else(|| m.width().unwrap_or(0));
            let height = rect
                .map(|r| r.height() as u32)
                .filter(|&h| h > 0)
                .unwrap_or_else(|| m.height().unwrap_or(0));
            let is_primary = primary_device
                .as_deref()
                .map(|p| !p.is_empty() && p == dev_name)
                .unwrap_or(id == 0);

            let friendly = m
                .name()
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    if is_primary {
                        "Primary".to_string()
                    } else {
                        format!("Display {}", id + 1)
                    }
                });

            let label = if is_primary {
                format!("{friendly} ({width}x{height}) [Primary]")
            } else {
                format!("{friendly} ({width}x{height})")
            };

            out.push(MonitorInfo {
                id,
                name: label,
                width,
                height,
                is_primary,
                rect,
            });
        }

        Ok(out)
    }

    fn start_capture(
        &self,
        config: CaptureSessionConfig,
        stop_flag: Arc<AtomicBool>,
        on_frame: Box<dyn FnMut(RawFrameRef<'_>) + Send>,
        on_closed: Box<dyn FnOnce() + Send>,
    ) -> Result<Box<dyn CaptureHandle>> {
        let cursor = if config.with_cursor {
            CursorCaptureSettings::WithCursor
        } else {
            CursorCaptureSettings::WithoutCursor
        };

        // Disable the yellow WGC capture border when supported by Windows (Win11+).
        let border = if GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false) {
            DrawBorderSettings::WithoutBorder
        } else {
            DrawBorderSettings::Default
        };
        let secondary = SecondaryWindowSettings::Default;
        let min_interval = match config.min_update_interval_ms {
            Some(ms) if ms > 0 => MinimumUpdateIntervalSettings::Custom(Duration::from_millis(ms)),
            _ => MinimumUpdateIntervalSettings::Default,
        };
        let dirty = DirtyRegionSettings::Default;

        let flags = HandlerFlags {
            stop_flag: Arc::clone(&stop_flag),
            on_frame,
            on_closed: Some(on_closed),
        };

        let control = match config.target {
            CaptureTarget::Monitor(idx) => {
                let monitor = find_monitor(idx)?;
                let settings = Settings::new(
                    monitor,
                    cursor,
                    border,
                    secondary,
                    min_interval,
                    dirty,
                    ColorFormat::Bgra8,
                    flags,
                );
                WgcHandler::start_free_threaded(settings)
                    .map_err(|e| anyhow!("failed to start WGC monitor capture: {e}"))?
            }
            CaptureTarget::Window(ref title) => {
                let window = find_window_by_substring(title)?;
                let settings = Settings::new(
                    window,
                    cursor,
                    border,
                    secondary,
                    min_interval,
                    dirty,
                    ColorFormat::Bgra8,
                    flags,
                );
                WgcHandler::start_free_threaded(settings)
                    .map_err(|e| anyhow!("failed to start WGC window capture: {e}"))?
            }
        };

        Ok(Box::new(WgcHandle { control, stop_flag }))
    }
}
