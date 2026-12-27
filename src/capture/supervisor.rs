use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use xxhash_rust::xxh3::xxh3_64;

use crate::capture::{CaptureSessionConfig, CaptureTarget, FramePacer, ScreenCapturer};
#[cfg(windows)]
use crate::encode::h264_mf::{MfH264Encoder, target_bitrate_bps};
use crate::encode::jpeg::JpegEncoder;
use crate::encode::{BgraScaler, FramePipeline, H264Frame, PipelineConfig};
use crate::protocol::HostState;
use crate::server::hub::Hub;

const RETRY_INTERVAL: Duration = Duration::from_millis(500);
const MONITOR_POLL_INTERVAL: Duration = Duration::from_millis(120);
// Keep under str0m/browser 1.5s pause threshold so static pauses never stall the jitter buffer.
const H264_STATIC_KEEPALIVE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy)]
struct LiveCaptureParams {
    config: PipelineConfig,
    need_h264: bool,
    need_jpeg: bool,
}

/// Spawns the dedicated OS thread that owns all blocking screen capture, SIMD downscaling,
/// GPU/SW H.264 encoding, and JPEG encoding. Never runs on Tokio async worker threads.
pub fn spawn_capture_supervisor(
    capturer: Box<dyn ScreenCapturer>,
    hub: Arc<Hub>,
    with_cursor: bool,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("lanview-capture".to_string())
        .spawn(move || run_supervisor(capturer, hub, with_cursor))
        .expect("failed to spawn lanview-capture OS thread")
}

fn run_supervisor(capturer: Box<dyn ScreenCapturer>, hub: Arc<Hub>, with_cursor: bool) {
    info!("capture supervisor thread started (idle until viewer connects)");

    loop {
        // Sleep with ~0% CPU/GPU until at least one viewer is connected and stream is unpaused.
        let desired = hub.wait_until_active_or_shutdown();
        if desired.shutdown {
            break;
        }

        // Resolve target & refresh monitor list before starting session.
        let mut active_target = desired.target.clone();
        if let CaptureTarget::Monitor(requested_idx) = active_target {
            match capturer.enumerate_monitors() {
                Ok(monitors) if !monitors.is_empty() => {
                    let resolved_idx = if requested_idx < monitors.len() {
                        requested_idx
                    } else {
                        let primary_idx = monitors
                            .iter()
                            .position(|m| m.is_primary)
                            .unwrap_or(0);
                        warn!(
                            requested_idx,
                            primary_idx, "selected monitor unavailable; falling back to primary"
                        );
                        primary_idx
                    };
                    active_target = CaptureTarget::Monitor(resolved_idx);
                    hub.update_monitors(monitors, resolved_idx);
                }
                Ok(_) => {
                    hub.set_host_status(
                        HostState::Locked,
                        Some("Display unavailable (host locked or sleeping)".to_string()),
                    );
                    hub.sleep_interruptible(RETRY_INTERVAL);
                    continue;
                }
                Err(err) => {
                    warn!("monitor enumeration failed: {err}");
                    hub.set_host_status(
                        HostState::Reconnecting,
                        Some("Waiting for display access...".to_string()),
                    );
                    hub.sleep_interruptible(RETRY_INTERVAL);
                    continue;
                }
            }
        }

        // Shared live settings between supervisor control loop and WGC frame callback.
        let live_params = Arc::new(Mutex::new(LiveCaptureParams {
            config: desired.config,
            need_h264: hub.webrtc_enabled() && desired.h264_viewers > 0,
            need_jpeg: desired.jpeg_viewers > 0,
        }));
        let desired_keyframe_ver = Arc::new(AtomicU64::new(desired.keyframe_version));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let closed_flag = Arc::new(AtomicBool::new(false));

        let mut seen_config_ver = desired.config_version;
        let seen_target_ver = desired.target_version;

        let session_cfg = CaptureSessionConfig {
            target: active_target.clone(),
            with_cursor,
            // Native DWM cadence; FramePacer gates before GPU->CPU staging copy to avoid 144Hz->48fps quantization.
            min_update_interval_ms: None,
        };

        let hub_cb = Arc::clone(&hub);
        let params_gate = Arc::clone(&live_params);
        let params_cb = Arc::clone(&live_params);
        let kf_gate = Arc::clone(&desired_keyframe_ver);
        let kf_cb = Arc::clone(&desired_keyframe_ver);
        let seen_kf_ver = Arc::new(AtomicU64::new(0));
        let seen_kf_gate = Arc::clone(&seen_kf_ver);
        let pacer = Arc::new(Mutex::new(FramePacer::new()));
        let pacer_gate = Arc::clone(&pacer);
        let pacer_ctrl = Arc::clone(&pacer);

        let should_capture = Box::new(move |now: Instant| {
            let force = kf_gate.load(Ordering::Relaxed) != seen_kf_gate.load(Ordering::Relaxed);
            let interval = params_gate.lock().unwrap().config.min_frame_interval();
            let mut p = pacer_gate.lock().unwrap();
            let ok = p.should_accept(now, interval, force);
            if ok {
                p.mark_emitted(now, interval);
            }
            ok
        });

        struct CapturedFrame {
            width: u32,
            height: u32,
            timestamp_ms: u64,
            captured_at: Instant,
            bgra: Vec<u8>,
        }
        struct Mailbox {
            latest: Option<CapturedFrame>,
            recycle: Option<Vec<u8>>,
            closed: bool,
        }
        let mailbox = Arc::new((
            Mutex::new(Mailbox {
                latest: None,
                recycle: None,
                closed: false,
            }),
            Condvar::new(),
        ));
        let mailbox_tx = Arc::clone(&mailbox);
        let mailbox_rx = Arc::clone(&mailbox);

        // Decouple GPU/CPU encoding onto its own OS thread so WGC FrameArrived returns in <1ms.
        let encode_thread = thread::Builder::new()
            .name("lanview-encode".to_string())
            .spawn(move || {
                let mut scaler = BgraScaler::new();
                let mut jpeg_pipeline = FramePipeline::new(JpegEncoder::new());
                #[cfg(windows)]
                let mut h264_encoder: Option<MfH264Encoder> = None;
                #[cfg(windows)]
                let mut h264_scratch: Vec<u8> = Vec::with_capacity(128 * 1024);
                #[cfg(windows)]
                let mut h264_failed_until: Option<Instant> = None;

                let mut last_hash: Option<u64> = None;
                let mut last_dims: (u32, u32) = (0, 0);
                let mut last_cfg_key: Option<(u32, u32, u8)> = None;
                let mut last_h264_emit = Instant::now() - Duration::from_secs(5);
                let mut fps_window_start = Instant::now();
                let mut fps_window_frames: u32 = 0;
                let mut measured_fps: f32 = 0.0;
                let mut notified_active = false;

                loop {
                    let frame = {
                        let (lock, cvar) = &*mailbox_rx;
                        let mut mb = lock.lock().unwrap();
                        while mb.latest.is_none() && !mb.closed {
                            mb = cvar.wait(mb).unwrap();
                        }
                        match mb.latest.take() {
                            Some(f) => f,
                            None => break,
                        }
                    };

                    let params = *params_cb.lock().unwrap();
                    let cfg = params.config;
                    let current_kf = kf_cb.load(Ordering::Relaxed);
                    let force_keyframe = current_kf != seen_kf_ver.load(Ordering::Relaxed);
                    let now = frame.captured_at;

                    let hash = xxh3_64(&frame.bgra);
                    let cfg_key = (cfg.max_width, cfg.max_height, cfg.quality);
                    let is_static = !force_keyframe
                        && last_hash == Some(hash)
                        && last_dims == (frame.width, frame.height)
                        && last_cfg_key == Some(cfg_key);

                    let h264_keepalive_due = params.need_h264
                        && now.duration_since(last_h264_emit) >= H264_STATIC_KEEPALIVE;

                    if is_static && !h264_keepalive_due {
                        if !notified_active {
                            hub_cb.set_host_status(HostState::Active, None);
                            notified_active = true;
                        }
                        let mut mb = mailbox_rx.0.lock().unwrap();
                        if mb.recycle.is_none() {
                            mb.recycle = Some(frame.bgra);
                        }
                        continue;
                    }

                    let scaled_res = scaler.scale_if_needed(
                        &frame.bgra,
                        frame.width,
                        frame.height,
                        cfg.max_width,
                        cfg.max_height,
                    );
                    let (dst_w, dst_h, scaled_bgra) = match scaled_res {
                        Ok(v) => v,
                        Err(err) => {
                            warn!("SIMD resize failed: {err}");
                            let mut mb = mailbox_rx.0.lock().unwrap();
                            if mb.recycle.is_none() {
                                mb.recycle = Some(frame.bgra);
                            }
                            continue;
                        }
                    };

                    let mut emitted_any = false;

                    // 1. Hardware/SW Media Foundation H.264 path (for WebRTC viewers)
                    #[cfg(windows)]
                    if params.need_h264 {
                        let can_try = h264_failed_until.map(|t| now >= t).unwrap_or(true);
                        if can_try {
                            let bitrate =
                                target_bitrate_bps(dst_w, dst_h, cfg.quality, cfg.max_fps);
                            let need_reinit = match &h264_encoder {
                                Some(enc) => !enc.matches_params(dst_w, dst_h, cfg.max_fps, bitrate),
                                None => true,
                            };
                            if need_reinit {
                                h264_encoder = None;
                                match MfH264Encoder::new(dst_w, dst_h, cfg.max_fps, bitrate) {
                                    Ok(enc) => {
                                        info!(
                                            backend = enc.backend_name(),
                                            kind = ?enc.backend_kind(),
                                            dims = ?enc.dimensions(),
                                            fps = cfg.max_fps,
                                            bitrate_kbps = bitrate / 1000,
                                            "H.264 encoder active"
                                        );
                                        h264_encoder = Some(enc);
                                        h264_failed_until = None;
                                    }
                                    Err(err) => {
                                        warn!("H.264 encoder init failed: {err}");
                                        h264_failed_until = Some(now + Duration::from_secs(5));
                                    }
                                }
                            }

                            if let Some(enc) = h264_encoder.as_mut() {
                                match enc.encode_bgra(scaled_bgra, force_keyframe, &mut h264_scratch)
                                {
                                    Ok(Some(unit)) => {
                                        let h264_frame = Arc::new(H264Frame {
                                            width: dst_w,
                                            height: dst_h,
                                            is_keyframe: unit.is_keyframe,
                                            captured_at: now,
                                            annex_b: Arc::from(h264_scratch.as_slice()),
                                        });
                                        hub_cb.publish_h264_frame(h264_frame, measured_fps);
                                        last_h264_emit = now;
                                        emitted_any = true;
                                    }
                                    Ok(None) => {}
                                    Err(err) => {
                                        warn!("H.264 encode error (resetting encoder): {err}");
                                        h264_encoder = None;
                                    }
                                }
                            }
                        }
                    } else {
                        #[cfg(windows)]
                        if h264_encoder.is_some() {
                            h264_encoder = None;
                        }
                    }

                    // 2. JPEG fallback path (only runs when a viewer is in JPEG mode)
                    if params.need_jpeg && (!is_static || force_keyframe) {
                        match jpeg_pipeline.encode_prescaled(
                            scaled_bgra,
                            dst_w,
                            dst_h,
                            frame.timestamp_ms,
                            cfg.quality,
                        ) {
                            Ok(enc_frame) => {
                                hub_cb.publish_frame(enc_frame, measured_fps);
                                emitted_any = true;
                            }
                            Err(err) => {
                                warn!("JPEG encode error: {err}");
                            }
                        }
                    }

                    seen_kf_ver.store(current_kf, Ordering::Relaxed);
                    last_hash = Some(hash);
                    last_dims = (frame.width, frame.height);
                    last_cfg_key = Some(cfg_key);

                    // Return BGRA buffer to recycle slot to avoid per-frame 8MB allocations.
                    {
                        let mut mb = mailbox_rx.0.lock().unwrap();
                        if mb.recycle.is_none() {
                            mb.recycle = Some(frame.bgra);
                        }
                    }

                    if emitted_any {
                        fps_window_frames += 1;
                        let dt = now.duration_since(fps_window_start).as_secs_f32();
                        if dt >= 1.0 {
                            measured_fps = (fps_window_frames as f32) / dt;
                            fps_window_frames = 0;
                            fps_window_start = now;
                        }
                        if !notified_active {
                            hub_cb.set_host_status(HostState::Active, None);
                            notified_active = true;
                        }
                    }
                }
            })
            .expect("failed to spawn lanview-encode OS thread");

        let on_frame = Box::new(move |raw: crate::capture::RawFrameRef<'_>| {
            let (lock, cvar) = &*mailbox_tx;
            let mut mb = lock.lock().unwrap();
            if mb.closed {
                return;
            }
            let mut buf = mb
                .recycle
                .take()
                .or_else(|| mb.latest.take().map(|old| old.bgra))
                .unwrap_or_else(|| Vec::with_capacity(raw.bgra.len()));
            buf.clear();
            buf.extend_from_slice(raw.bgra);
            mb.latest = Some(CapturedFrame {
                width: raw.width,
                height: raw.height,
                timestamp_ms: raw.timestamp_ms,
                captured_at: raw.captured_at,
                bgra: buf,
            });
            cvar.notify_one();
        });

        let closed_cb = Arc::clone(&closed_flag);
        let on_closed = Box::new(move || {
            closed_cb.store(true, Ordering::SeqCst);
        });

        let handle = match capturer.start_capture(
            session_cfg,
            Arc::clone(&stop_flag),
            Some(should_capture),
            on_frame,
            on_closed,
        ) {
            Ok(h) => {
                debug!(?active_target, "capture session started");
                h
            }
            Err(err) => {
                {
                    let (lock, cvar) = &*mailbox;
                    lock.lock().unwrap().closed = true;
                    cvar.notify_all();
                }
                let _ = encode_thread.join();
                warn!(?active_target, "capture start failed (will retry): {err}");
                let (state, msg) = match &active_target {
                    CaptureTarget::Window(title) => (
                        HostState::Reconnecting,
                        format!("Waiting for window \"{title}\"..."),
                    ),
                    CaptureTarget::Monitor(_) => (
                        HostState::Locked,
                        "Display capture interrupted (host locked or busy)".to_string(),
                    ),
                };
                hub.set_host_status(state, Some(msg));
                hub.sleep_interruptible(RETRY_INTERVAL);
                continue;
            }
        };

        // Supervise active session until idle, pause, target switch, shutdown, or OS close.
        let mut interrupted_by_os = false;
        loop {
            let st = hub.wait_for_change_timeout(MONITOR_POLL_INTERVAL);

            if st.shutdown || !st.should_capture() {
                debug!("stopping capture session (idle, paused, or shutdown)");
                break;
            }

            if st.target_version != seen_target_ver {
                debug!("restarting capture session for target change");
                break;
            }

            {
                let mut lp = live_params.lock().unwrap();
                if st.config_version != seen_config_ver {
                    if lp.config.max_fps != st.config.max_fps {
                        pacer_ctrl.lock().unwrap().reset();
                    }
                    lp.config = st.config;
                    seen_config_ver = st.config_version;
                }
                lp.need_h264 = hub.webrtc_enabled() && st.h264_viewers > 0;
                lp.need_jpeg = st.jpeg_viewers > 0;
            }

            desired_keyframe_ver.store(st.keyframe_version, Ordering::Relaxed);

            if closed_flag.load(Ordering::SeqCst) || handle.is_finished() {
                interrupted_by_os = true;
                break;
            }
        }

        // Always tear down WGC and encoder thread cleanly (releasing GPU encoder immediately).
        stop_flag.store(true, Ordering::SeqCst);
        if let Err(err) = handle.stop() {
            debug!("capture session stop reported: {err}");
        }
        {
            let (lock, cvar) = &*mailbox;
            lock.lock().unwrap().closed = true;
            cvar.notify_all();
        }
        let _ = encode_thread.join();

        if hub.is_shutdown() {
            break;
        }

        if interrupted_by_os {
            warn!("capture session closed by OS (lock screen, monitor change, or window closed); retrying");
            let (state, msg) = match &active_target {
                CaptureTarget::Window(title) => (
                    HostState::Reconnecting,
                    Some(format!("Window \"{title}\" closed or minimized; waiting...")),
                ),
                CaptureTarget::Monitor(_) => (
                    HostState::Locked,
                    Some("Host display locked or changed; reconnecting...".to_string()),
                ),
            };
            hub.set_host_status(state, msg);
            hub.sleep_interruptible(RETRY_INTERVAL);
        }
    }

    info!("capture supervisor thread exited cleanly");
}
