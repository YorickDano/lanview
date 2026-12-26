use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

use crate::capture::{CaptureSessionConfig, CaptureTarget, ScreenCapturer};
use crate::encode::jpeg::JpegEncoder;
use crate::encode::{FramePipeline, PipelineConfig, ProcessOutcome};
use crate::protocol::HostState;
use crate::server::hub::Hub;

const RETRY_INTERVAL: Duration = Duration::from_millis(500);
const MONITOR_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Spawns the dedicated OS thread that owns all blocking screen capture, SIMD downscaling,
/// and JPEG encoding work. Never runs on Tokio async worker threads.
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
        // Sleep with ~0% CPU until at least one viewer is connected and stream is unpaused.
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
        let live_config = Arc::new(Mutex::new(desired.config));
        let desired_keyframe_ver = Arc::new(AtomicU64::new(desired.keyframe_version));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let closed_flag = Arc::new(AtomicBool::new(false));

        let mut seen_config_ver = desired.config_version;
        let seen_target_ver = desired.target_version;

        let session_cfg = CaptureSessionConfig {
            target: active_target.clone(),
            with_cursor,
            // Use a fast floor (16ms ~60Hz) and pace accurately in software so live FPS changes
            // take effect immediately without restarting the OS capture session.
            min_update_interval_ms: Some(16),
        };

        let hub_cb = Arc::clone(&hub);
        let cfg_cb = Arc::clone(&live_config);
        let kf_cb = Arc::clone(&desired_keyframe_ver);
        let mut pipeline = FramePipeline::new(JpegEncoder::new());
        let mut last_kf_ver: u64 = 0;
        let mut last_emit = Instant::now() - Duration::from_secs(1);
        let mut fps_window_start = Instant::now();
        let mut fps_window_frames: u32 = 0;
        let mut measured_fps: f32 = 0.0;
        let mut notified_active = false;

        let on_frame = Box::new(move |raw: crate::capture::RawFrameRef<'_>| {
            let cfg: PipelineConfig = *cfg_cb.lock().unwrap();
            let current_kf = kf_cb.load(Ordering::Relaxed);
            let force_encode = current_kf != last_kf_ver;

            let now = Instant::now();
            if !force_encode && now.duration_since(last_emit) < cfg.min_frame_interval() {
                return;
            }

            if force_encode {
                pipeline.invalidate_cache();
            }

            match pipeline.process_bgra(
                raw.bgra,
                raw.width,
                raw.height,
                raw.timestamp_ms,
                cfg,
                force_encode,
            ) {
                Ok(ProcessOutcome::Encoded { frame, .. }) => {
                    last_kf_ver = current_kf;
                    last_emit = now;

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
                    hub_cb.publish_frame(frame, measured_fps);
                }
                Ok(ProcessOutcome::SkippedStatic { .. }) => {
                    last_kf_ver = current_kf;
                    if !notified_active {
                        hub_cb.set_host_status(HostState::Active, None);
                        notified_active = true;
                    }
                }
                Err(err) => {
                    warn!("frame pipeline error: {err}");
                }
            }
        });

        let closed_cb = Arc::clone(&closed_flag);
        let on_closed = Box::new(move || {
            closed_cb.store(true, Ordering::SeqCst);
        });

        let handle = match capturer.start_capture(
            session_cfg,
            Arc::clone(&stop_flag),
            on_frame,
            on_closed,
        ) {
            Ok(h) => {
                debug!(?active_target, "capture session started");
                h
            }
            Err(err) => {
                warn!(?active_target, "capture start failed (will retry): {err}");
                let (state, msg) = match &active_target {
                    CaptureTarget::Window(title) => (
                        HostState::Reconnecting,
                        Some(format!("Waiting for window \"{title}\"..."))
                    ),
                    CaptureTarget::Monitor(_) => (
                        HostState::Locked,
                        Some("Display capture interrupted (host locked or busy)".to_string()),
                    ),
                };
                hub.set_host_status(state, Some(msg.unwrap_or_default()));
                hub.sleep_interruptible(RETRY_INTERVAL);
                continue;
            }
        };

        // Supervise the active capture session until idle, pause, target switch, shutdown, or OS close.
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

            if st.config_version != seen_config_ver {
                *live_config.lock().unwrap() = st.config;
                seen_config_ver = st.config_version;
            }

            desired_keyframe_ver.store(st.keyframe_version, Ordering::Relaxed);

            if closed_flag.load(Ordering::SeqCst) || handle.is_finished() {
                interrupted_by_os = true;
                break;
            }
        }

        // Always tear down the OS capture session cleanly before sleeping or restarting.
        stop_flag.store(true, Ordering::SeqCst);
        if let Err(err) = handle.stop() {
            debug!("capture session stop reported: {err}");
        }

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
