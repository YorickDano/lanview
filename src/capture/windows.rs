use std::collections::HashMap;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use tracing::{info, warn};
use windows::Foundation::Metadata::ApiInformation;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
    GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
    IDXGIDevice,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::{BOOL, HSTRING, IInspectable, Interface};
use windows_capture::d3d11::StagingTexture;
use windows_capture::dxgi_duplication_api::{
    DxgiDuplicationApi, DxgiDuplicationFormat, Error as DxgiError,
};
use windows_capture::monitor::Monitor;
use windows_capture::window::Window;

use crate::capture::{
    CaptureHandle, CaptureSessionConfig, CaptureTarget, RawFrameRef, ScreenCapturer, now_unix_ms,
};
use crate::protocol::{MonitorInfo, MonitorRect};

const FRAME_POOL_BUFFERS: i32 = 2;

pub struct WindowsCapturer;

struct StagingCopy {
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

struct CallbackState {
    stop_flag: Arc<AtomicBool>,
    closed_flag: Arc<AtomicBool>,
    d3d_device: ID3D11Device,
    d3d_context: ID3D11DeviceContext,
    direct3d_device: IDirect3DDevice,
    last_size: SizeInt32,
    staging: Option<StagingCopy>,
    raw_bgra: Vec<u8>,
    should_capture: Option<Box<dyn FnMut(Instant) -> bool + Send>>,
    on_frame: Box<dyn FnMut(RawFrameRef<'_>) + Send>,
}

// SAFETY: Access to D3D11/WinRT COM interfaces inside CallbackState is strictly serialized
// behind a Mutex (single thread at a time) under MTA WinRT initialization.
unsafe impl Send for CallbackState {}

struct DxgiHandle {
    stop_flag: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl DxgiHandle {
    fn stop_inner(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl CaptureHandle for DxgiHandle {
    fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    fn stop(mut self: Box<Self>) -> Result<()> {
        self.stop_inner();
        Ok(())
    }
}

impl Drop for DxgiHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn blend_dxgi_cursor(
    bgra: &mut [u8],
    width: u32,
    height: u32,
    pos_x: i32,
    pos_y: i32,
    shape: &[u8],
    info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO,
) {
    let cw = info.Width as i32;
    let pitch = info.Pitch as usize;
    let frame_w = width as i32;
    let frame_h = height as i32;
    let stype = info.Type as i32;

    if stype == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 {
        let ch = (info.Height / 2) as i32;
        for y in 0..ch {
            let dy = pos_y + y;
            if dy < 0 || dy >= frame_h {
                continue;
            }
            let and_row = (y as usize) * pitch;
            let xor_row = ((y + ch) as usize) * pitch;
            for x in 0..cw {
                let dx = pos_x + x;
                if dx < 0 || dx >= frame_w {
                    continue;
                }
                let byte_idx = (x as usize) / 8;
                let mask = 0x80u8 >> ((x as usize) % 8);
                let Some(&and_b) = shape.get(and_row + byte_idx) else {
                    continue;
                };
                let Some(&xor_b) = shape.get(xor_row + byte_idx) else {
                    continue;
                };
                let and_bit = (and_b & mask) != 0;
                let xor_bit = (xor_b & mask) != 0;
                let off = ((dy as usize) * (width as usize) + (dx as usize)) * 4;
                match (and_bit, xor_bit) {
                    (false, false) => {
                        bgra[off] = 0;
                        bgra[off + 1] = 0;
                        bgra[off + 2] = 0;
                    }
                    (false, true) => {
                        bgra[off] = 255;
                        bgra[off + 1] = 255;
                        bgra[off + 2] = 255;
                    }
                    (true, true) => {
                        bgra[off] ^= 255;
                        bgra[off + 1] ^= 255;
                        bgra[off + 2] ^= 255;
                    }
                    (true, false) => {}
                }
            }
        }
    } else if stype == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0
        || stype == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0
    {
        let ch = info.Height as i32;
        let is_masked = stype == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0;
        for y in 0..ch {
            let dy = pos_y + y;
            if dy < 0 || dy >= frame_h {
                continue;
            }
            let row_off = (y as usize) * pitch;
            for x in 0..cw {
                let dx = pos_x + x;
                if dx < 0 || dx >= frame_w {
                    continue;
                }
                let src_off = row_off + (x as usize) * 4;
                if src_off + 4 > shape.len() {
                    continue;
                }
                let sb = shape[src_off];
                let sg = shape[src_off + 1];
                let sr = shape[src_off + 2];
                let sa = shape[src_off + 3];
                let dst_off = ((dy as usize) * (width as usize) + (dx as usize)) * 4;
                if is_masked {
                    if sa != 0 {
                        bgra[dst_off] ^= sb;
                        bgra[dst_off + 1] ^= sg;
                        bgra[dst_off + 2] ^= sr;
                    } else {
                        bgra[dst_off] = sb;
                        bgra[dst_off + 1] = sg;
                        bgra[dst_off + 2] = sr;
                    }
                } else if sa == 255 {
                    bgra[dst_off] = sb;
                    bgra[dst_off + 1] = sg;
                    bgra[dst_off + 2] = sr;
                } else if sa > 0 {
                    let a = u16::from(sa);
                    let inv = 255 - a;
                    bgra[dst_off] = ((u16::from(sb) * a + u16::from(bgra[dst_off]) * inv) / 255) as u8;
                    bgra[dst_off + 1] =
                        ((u16::from(sg) * a + u16::from(bgra[dst_off + 1]) * inv) / 255) as u8;
                    bgra[dst_off + 2] =
                        ((u16::from(sr) * a + u16::from(bgra[dst_off + 2]) * inv) / 255) as u8;
                }
            }
        }
    }
}

struct CaptureCallbacks {
    should_capture: Option<Box<dyn FnMut(Instant) -> bool + Send>>,
    on_frame: Box<dyn FnMut(RawFrameRef<'_>) + Send>,
    on_closed: Box<dyn FnOnce() + Send>,
}

fn start_dxgi_monitor_capture(
    monitor_idx: usize,
    with_cursor: bool,
    stop_flag: Arc<AtomicBool>,
    callbacks: CaptureCallbacks,
) -> std::result::Result<Box<dyn CaptureHandle>, (anyhow::Error, CaptureCallbacks)> {
    let (init_tx, init_rx) =
        mpsc::sync_channel::<std::result::Result<(), (anyhow::Error, CaptureCallbacks)>>(1);
    let finished = Arc::new(AtomicBool::new(false));
    let stop_cb = Arc::clone(&stop_flag);
    let finished_cb = Arc::clone(&finished);

    let thread = thread::Builder::new()
        .name("lanview-dxgi".to_string())
        .spawn(move || {
            let monitor = match find_monitor(monitor_idx) {
                Ok(m) => m,
                Err(err) => {
                    let _ = init_tx.send(Err((err, callbacks)));
                    finished_cb.store(true, Ordering::SeqCst);
                    return;
                }
            };
            let mut dup = match DxgiDuplicationApi::new_options(
                monitor,
                &[DxgiDuplicationFormat::Bgra8],
            ) {
                Ok(d) => {
                    let _ = init_tx.send(Ok(()));
                    d
                }
                Err(err) => {
                    let _ = init_tx.send(Err((
                        anyhow!("DXGI Desktop Duplication init failed: {err}"),
                        callbacks,
                    )));
                    finished_cb.store(true, Ordering::SeqCst);
                    return;
                }
            };
            let CaptureCallbacks {
                mut should_capture,
                mut on_frame,
                on_closed,
            } = callbacks;
            let mut on_closed_opt = Some(on_closed);

            info!(monitor_idx, "DXGI Desktop Duplication active (native display refresh)");

            let mut staging: Option<StagingTexture> = None;
            let mut raw_bgra: Vec<u8> = Vec::new();
            let mut out_bgra: Vec<u8> = Vec::new();
            let mut last_dims: (u32, u32) = (0, 0);
            let mut last_deliver = Instant::now();
            let mut cursor_buf: Vec<u8> = Vec::new();
            let mut cursor_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            let mut cursor_pos: (i32, i32) = (0, 0);
            let mut cursor_visible = false;

            while !stop_cb.load(Ordering::Relaxed) {
                match dup.acquire_next_frame(25) {
                    Ok(mut frame) => {
                        let info = *frame.frame_info();
                        if with_cursor {
                            if info.LastMouseUpdateTime != 0 {
                                cursor_visible = info.PointerPosition.Visible.as_bool();
                                cursor_pos = (
                                    info.PointerPosition.Position.x,
                                    info.PointerPosition.Position.y,
                                );
                            }
                            if info.PointerShapeBufferSize > 0 {
                                let needed = info.PointerShapeBufferSize as usize;
                                if cursor_buf.len() < needed {
                                    cursor_buf.resize(needed, 0);
                                }
                                let mut req = 0u32;
                                let ok = unsafe {
                                    frame.duplication().GetFramePointerShape(
                                        needed as u32,
                                        cursor_buf.as_mut_ptr().cast(),
                                        &mut req,
                                        &mut cursor_info,
                                    )
                                };
                                if ok.is_err() {
                                    cursor_buf.clear();
                                } else {
                                    cursor_buf.truncate(req as usize);
                                }
                            }
                        }

                        // Ignore pure metadata ticks; rate-limit cursor-only ticks (1000Hz mice)
                        // so they never steal FramePacer slots from 60fps video frames.
                        let has_desktop_update = info.LastPresentTime != 0;
                        let has_cursor_update = with_cursor && info.LastMouseUpdateTime != 0;
                        if !has_desktop_update
                            && (!has_cursor_update || last_deliver.elapsed() < Duration::from_millis(16))
                        {
                            continue;
                        }

                        let captured_at = Instant::now();
                        if let Some(ref mut gate) = should_capture
                            && !gate(captured_at)
                        {
                            continue;
                        }

                        let width = frame.width();
                        let height = frame.height();
                        if width == 0 || height == 0 {
                            continue;
                        }

                        let t_copy = Instant::now();
                        let fmt = frame.texture_desc().Format;
                        let need_staging = match &staging {
                            Some(s) => {
                                let d = s.desc();
                                d.Width != width || d.Height != height || d.Format != fmt
                            }
                            None => true,
                        };
                        if need_staging {
                            match StagingTexture::new(frame.device(), width, height, fmt) {
                                Ok(s) => staging = Some(s),
                                Err(err) => {
                                    warn!("DXGI staging texture alloc failed: {err}");
                                    continue;
                                }
                            }
                        }

                        let copied = match frame.buffer_with(staging.as_mut().unwrap()) {
                            Ok(fb) => {
                                let slice = fb.as_nopadding_buffer(&mut raw_bgra);
                                let expected = (width as usize) * (height as usize) * 4;
                                if slice.len() == expected {
                                    out_bgra.clear();
                                    out_bgra.extend_from_slice(slice);
                                    true
                                } else {
                                    false
                                }
                            }
                            Err(err) => {
                                warn!("DXGI frame copy failed: {err}");
                                false
                            }
                        };
                        drop(frame);
                        if !copied {
                            continue;
                        }

                        if with_cursor && cursor_visible && !cursor_buf.is_empty() {
                            blend_dxgi_cursor(
                                &mut out_bgra,
                                width,
                                height,
                                cursor_pos.0,
                                cursor_pos.1,
                                &cursor_buf,
                                &cursor_info,
                            );
                        }

                        let copy_us = t_copy.elapsed().as_micros() as u64;
                        last_dims = (width, height);
                        last_deliver = captured_at;
                        (on_frame)(RawFrameRef {
                            width,
                            height,
                            bgra: &out_bgra,
                            timestamp_ms: now_unix_ms(),
                            captured_at,
                            copy_us,
                        });
                    }
                    Err(DxgiError::Timeout) => {
                        // Static screen keepalive so H.264 stream stays alive without CPU load.
                        if last_dims.0 > 0
                            && last_dims.1 > 0
                            && last_deliver.elapsed() >= Duration::from_millis(500)
                        {
                            let now = Instant::now();
                            last_deliver = now;
                            (on_frame)(RawFrameRef {
                                width: last_dims.0,
                                height: last_dims.1,
                                bgra: &out_bgra,
                                timestamp_ms: now_unix_ms(),
                                captured_at: now,
                                copy_us: 0,
                            });
                        }
                    }
                    Err(DxgiError::AccessLost) => {
                        warn!("DXGI Desktop Duplication access lost (display/UAC change)");
                        if let Some(cb) = on_closed_opt.take() {
                            cb();
                        }
                        break;
                    }
                    Err(err) => {
                        warn!("DXGI Desktop Duplication error: {err}");
                        if let Some(cb) = on_closed_opt.take() {
                            cb();
                        }
                        break;
                    }
                }
            }

            finished_cb.store(true, Ordering::SeqCst);
        })
        .expect("failed to spawn lanview-dxgi thread");

    match init_rx.recv() {
        Ok(Ok(())) => Ok(Box::new(DxgiHandle {
            stop_flag,
            finished,
            thread: Some(thread),
        })),
        Ok(Err(returned)) => {
            let _ = thread.join();
            Err(returned)
        }
        Err(_) => {
            let _ = thread.join();
            unreachable!("DXGI init channel closed before sending result")
        }
    }
}

struct WgcHandle {
    item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    frame_token: i64,
    closed_token: i64,
    stop_flag: Arc<AtomicBool>,
    closed_flag: Arc<AtomicBool>,
    closed_once: AtomicBool,
    state: Arc<Mutex<CallbackState>>,
}

// SAFETY: WgcHandle is owned by a single capture supervisor thread and only closed/dropped once.
unsafe impl Send for WgcHandle {}

impl WgcHandle {
    fn close_inner(&self) {
        if self.closed_once.swap(true, Ordering::SeqCst) {
            return;
        }
        self.stop_flag.store(true, Ordering::SeqCst);
        let _ = self.frame_pool.RemoveFrameArrived(self.frame_token);
        let _ = self.item.RemoveClosed(self.closed_token);
        // Wait for any in-flight FrameArrived callback to finish before closing the pool.
        let _guard = self.state.lock();
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

impl Drop for WgcHandle {
    fn drop(&mut self) {
        self.close_inner();
    }
}

impl CaptureHandle for WgcHandle {
    fn is_finished(&self) -> bool {
        self.stop_flag.load(Ordering::SeqCst) || self.closed_flag.load(Ordering::SeqCst)
    }

    fn stop(self: Box<Self>) -> Result<()> {
        self.close_inner();
        Ok(())
    }
}

fn ensure_staging<'a>(
    slot: &'a mut Option<StagingCopy>,
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<&'a ID3D11Texture2D> {
    let needs_new = match slot {
        Some(s) => s.width != width || s.height != height || s.format != format,
        None => true,
    };
    if needs_new {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut tex = None;
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .context("CreateTexture2D(staging) failed")?;
        }
        let texture = tex.ok_or_else(|| anyhow!("CreateTexture2D returned null"))?;
        *slot = Some(StagingCopy {
            texture,
            width,
            height,
            format,
        });
    }
    Ok(&slot.as_ref().unwrap().texture)
}

fn copy_frame_to_bgra(
    frame: &Direct3D11CaptureFrame,
    d3d_device: &ID3D11Device,
    d3d_context: &ID3D11DeviceContext,
    staging_slot: &mut Option<StagingCopy>,
    raw_bgra: &mut Vec<u8>,
) -> Result<(u32, u32)> {
    let surface = frame.Surface()?;
    let dxgi_access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
    let src_tex: ID3D11Texture2D = unsafe { dxgi_access.GetInterface()? };
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { src_tex.GetDesc(&mut desc) };

    let width = desc.Width;
    let height = desc.Height;
    if width == 0 || height == 0 {
        return Ok((0, 0));
    }

    let staging = ensure_staging(staging_slot, d3d_device, width, height, desc.Format)?;
    unsafe {
        d3d_context.CopyResource(staging, &src_tex);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        d3d_context
            .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .context("ID3D11DeviceContext::Map(staging) failed")?;

        let row_bytes = (width as usize) * 4;
        let total_bytes = row_bytes * (height as usize);
        if raw_bgra.len() != total_bytes {
            raw_bgra.resize(total_bytes, 0);
        }

        let pitch = mapped.RowPitch as usize;
        let src_ptr = mapped.pData as *const u8;
        if !src_ptr.is_null() {
            if pitch == row_bytes {
                std::ptr::copy_nonoverlapping(src_ptr, raw_bgra.as_mut_ptr(), total_bytes);
            } else {
                for y in 0..(height as usize) {
                    std::ptr::copy_nonoverlapping(
                        src_ptr.add(y * pitch),
                        raw_bgra.as_mut_ptr().add(y * row_bytes),
                        row_bytes,
                    );
                }
            }
        }

        d3d_context.Unmap(staging, 0);
    }

    Ok((width, height))
}

fn create_d3d11_and_winrt_device() -> Result<(ID3D11Device, ID3D11DeviceContext, IDirect3DDevice)> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device = None;
    let mut level = D3D_FEATURE_LEVEL::default();
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut level),
            Some(&mut context),
        )
        .context("D3D11CreateDevice failed")?;
    }
    let device = device.ok_or_else(|| anyhow!("D3D11CreateDevice returned null device"))?;
    let context = context.ok_or_else(|| anyhow!("D3D11CreateDevice returned null context"))?;
    let dxgi: IDXGIDevice = device.cast()?;
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? };
    let direct3d_device: IDirect3DDevice = inspectable.cast()?;
    Ok((device, context, direct3d_device))
}

fn create_capture_item(target: &CaptureTarget) -> Result<GraphicsCaptureItem> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .context("failed to get IGraphicsCaptureItemInterop factory")?;
    match target {
        CaptureTarget::Monitor(idx) => {
            let monitor = find_monitor(*idx)?;
            let hmon = HMONITOR(monitor.as_raw_hmonitor());
            let item: GraphicsCaptureItem = unsafe {
                interop
                    .CreateForMonitor(hmon)
                    .context("CreateForMonitor failed")?
            };
            Ok(item)
        }
        CaptureTarget::Window(title) => {
            let window = find_window_by_substring(title)?;
            let hwnd = HWND(window.as_raw_hwnd());
            let item: GraphicsCaptureItem = unsafe {
                interop
                    .CreateForWindow(hwnd)
                    .context("CreateForWindow failed")?
            };
            Ok(item)
        }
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
    Err(anyhow!(
        "no visible window found with title containing \"{needle}\""
    ))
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
        should_capture: Option<Box<dyn FnMut(Instant) -> bool + Send>>,
        on_frame: Box<dyn FnMut(RawFrameRef<'_>) + Send>,
        on_closed: Box<dyn FnOnce() + Send>,
    ) -> Result<Box<dyn CaptureHandle>> {
        // Prefer DXGI Desktop Duplication for monitor capture: Windows 11 WGC caps 144Hz
        // displays at 48.0 fps (144/3), whereas DXGI captures at full native display refresh.
        let (should_capture, on_frame, on_closed) = if let CaptureTarget::Monitor(idx) = config.target
        {
            let callbacks = CaptureCallbacks {
                should_capture,
                on_frame,
                on_closed,
            };
            match start_dxgi_monitor_capture(
                idx,
                config.with_cursor,
                Arc::clone(&stop_flag),
                callbacks,
            ) {
                Ok(handle) => return Ok(handle),
                Err((err, returned)) => {
                    warn!("DXGI Desktop Duplication unavailable ({err}); falling back to WGC");
                    (returned.should_capture, returned.on_frame, returned.on_closed)
                }
            }
        } else {
            (should_capture, on_frame, on_closed)
        };

        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }

        let (d3d_device, d3d_context, direct3d_device) = create_d3d11_and_winrt_device()?;
        let item = create_capture_item(&config.target)?;
        let initial_size = item.Size().context("GraphicsCaptureItem::Size failed")?;

        // CreateFreeThreaded with 2 buffers avoids the 1-buffer/Win32-message-pump 48fps cap on 144Hz displays.
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &direct3d_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            FRAME_POOL_BUFFERS,
            initial_size,
        )
        .context("Direct3D11CaptureFramePool::CreateFreeThreaded failed")?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .context("CreateCaptureSession failed")?;

        if ApiInformation::IsPropertyPresent(
            &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
            &HSTRING::from("IsCursorCaptureEnabled"),
        )
        .unwrap_or(false)
        {
            let _ = session.SetIsCursorCaptureEnabled(config.with_cursor);
        }

        // Disable the yellow WGC capture border when supported by Windows (Win11+).
        if ApiInformation::IsPropertyPresent(
            &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
            &HSTRING::from("IsBorderRequired"),
        )
        .unwrap_or(false)
        {
            let _ = session.SetIsBorderRequired(false);
        }

        if let Some(ms) = config.min_update_interval_ms
            && ms > 0
            && ApiInformation::IsPropertyPresent(
                &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
                &HSTRING::from("MinUpdateInterval"),
            )
            .unwrap_or(false)
        {
            let _ = session.SetMinUpdateInterval(Duration::from_millis(ms).into());
        }

        let closed_flag = Arc::new(AtomicBool::new(false));
        let closed_cb_flag = Arc::clone(&closed_flag);
        let on_closed_slot = Arc::new(Mutex::new(Some(on_closed)));
        let closed_token = item.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(
            move |_, _| {
                closed_cb_flag.store(true, Ordering::SeqCst);
                if let Some(cb) = on_closed_slot.lock().unwrap().take() {
                    cb();
                }
                Ok(())
            },
        ))?;

        let state = Arc::new(Mutex::new(CallbackState {
            stop_flag: Arc::clone(&stop_flag),
            closed_flag: Arc::clone(&closed_flag),
            d3d_device,
            d3d_context,
            direct3d_device,
            last_size: initial_size,
            staging: None,
            raw_bgra: Vec::new(),
            should_capture,
            on_frame,
        }));
        let state_cb = Arc::clone(&state);

        let frame_token = frame_pool.FrameArrived(&TypedEventHandler::<
            Direct3D11CaptureFramePool,
            IInspectable,
        >::new(move |pool_opt, _| {
            let Some(pool) = pool_opt.as_ref() else {
                return Ok(());
            };
            let Ok(mut st) = state_cb.lock() else {
                return Ok(());
            };
            if st.stop_flag.load(Ordering::Relaxed) || st.closed_flag.load(Ordering::Relaxed) {
                return Ok(());
            }

            // Drain any stale frame so we always capture the freshest surface in the 2-buffer pool.
            let mut latest: Option<Direct3D11CaptureFrame> = None;
            while let Ok(f) = pool.TryGetNextFrame() {
                latest = Some(f);
            }
            let Some(frame) = latest else {
                return Ok(());
            };

            let content_size = match frame.ContentSize() {
                Ok(sz) => sz,
                Err(_) => return Ok(()),
            };
            if content_size.Width != st.last_size.Width || content_size.Height != st.last_size.Height
            {
                drop(frame);
                if content_size.Width > 0 && content_size.Height > 0 {
                    let _ = pool.Recreate(
                        &st.direct3d_device,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        FRAME_POOL_BUFFERS,
                        content_size,
                    );
                    st.last_size = content_size;
                }
                return Ok(());
            }

            let captured_at = Instant::now();
            if let Some(ref mut gate) = st.should_capture
                && !gate(captured_at)
            {
                drop(frame);
                return Ok(());
            }

            let t_copy = Instant::now();
            let CallbackState {
                d3d_device,
                d3d_context,
                staging,
                raw_bgra,
                on_frame,
                ..
            } = &mut *st;

            let dims = match copy_frame_to_bgra(&frame, d3d_device, d3d_context, staging, raw_bgra)
            {
                Ok(d) => d,
                Err(err) => {
                    warn!("WGC staging copy failed (skipping frame): {err}");
                    drop(frame);
                    return Ok(());
                }
            };
            // Release the WGC frame pool buffer immediately before handing pixels downstream.
            drop(frame);

            let (width, height) = dims;
            if width == 0 || height == 0 {
                return Ok(());
            }
            let copy_us = t_copy.elapsed().as_micros() as u64;
            let expected = (width as usize).saturating_mul(height as usize).saturating_mul(4);
            if raw_bgra.len() != expected {
                return Ok(());
            }

            (on_frame)(RawFrameRef {
                width,
                height,
                bgra: raw_bgra,
                timestamp_ms: now_unix_ms(),
                captured_at,
                copy_us,
            });
            Ok(())
        }))?;

        session
            .StartCapture()
            .context("GraphicsCaptureSession::StartCapture failed")?;

        Ok(Box::new(WgcHandle {
            item,
            frame_pool,
            session,
            frame_token,
            closed_token,
            stop_flag,
            closed_flag,
            closed_once: AtomicBool::new(false),
            state,
        }))
    }
}
