use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

use crate::audio::opus::OpusFrameEncoder;
use crate::audio::{AudioCapturer, AudioChunk, CaptureStopReason};
use crate::server::hub::Hub;

const RETRY_INTERVAL: Duration = Duration::from_millis(250);
const DEVICE_SWITCH_DELAY: Duration = Duration::from_millis(200);
const STOP_WATCH_POLL: Duration = Duration::from_millis(40);

/// Spawns the dedicated OS thread that owns WASAPI loopback capture and Opus encoding.
/// Sleeps at ~0% CPU until at least one viewer unmutes audio and the host is active/unmuted.
pub fn spawn_audio_supervisor(capturer: Box<dyn AudioCapturer>, hub: Arc<Hub>) -> JoinHandle<()> {
    thread::Builder::new()
        .name("lanview-audio".to_string())
        .spawn(move || run_audio_supervisor(capturer, hub))
        .expect("failed to spawn lanview-audio OS thread")
}

fn run_audio_supervisor(capturer: Box<dyn AudioCapturer>, hub: Arc<Hub>) {
    info!("audio supervisor thread started (idle until a viewer unmutes)");

    let audio_cfg = hub.audio_config();
    let mut encoder = match OpusFrameEncoder::new(audio_cfg.bitrate_kbps) {
        Ok(enc) => enc,
        Err(err) => {
            warn!("failed to initialize Opus encoder: {err}");
            hub.notify_audio_unavailable(format!("Audio encoder failed to initialize: {err}"));
            return;
        }
    };

    loop {
        let desired = hub.wait_until_audio_active_or_shutdown();
        if desired.shutdown {
            break;
        }

        encoder.reset();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let capture_done = Arc::new(AtomicBool::new(false));

        // Lightweight watcher wakes/stops WASAPI promptly when viewers mute, pause, or shut down.
        let watcher_hub = Arc::clone(&hub);
        let watcher_stop = Arc::clone(&stop_flag);
        let watcher_done = Arc::clone(&capture_done);
        let watcher = thread::Builder::new()
            .name("lanview-audio-watch".to_string())
            .spawn(move || {
                while !watcher_done.load(Ordering::Relaxed) {
                    let st = watcher_hub.wait_for_audio_change_timeout(STOP_WATCH_POLL);
                    if st.shutdown || !st.should_capture() {
                        watcher_stop.store(true, Ordering::SeqCst);
                        break;
                    }
                }
            })
            .ok();

        let hub_emit = Arc::clone(&hub);
        let mut on_chunk = |chunk: AudioChunk<'_>| {
            let now = Instant::now();
            let res = match chunk {
                AudioChunk::Samples(samples) => {
                    encoder.push_samples(samples, now, |pkt| {
                        hub_emit.publish_opus_packet(Arc::new(pkt));
                    })
                }
                AudioChunk::Silent { frames } => {
                    encoder.push_silence(frames, now, |pkt| {
                        hub_emit.publish_opus_packet(Arc::new(pkt));
                    })
                }
                AudioChunk::IdleTick => encoder.on_idle_tick(now, |pkt| {
                    hub_emit.publish_opus_packet(Arc::new(pkt));
                }),
            };
            if let Err(err) = res {
                warn!("Opus encode error: {err}");
            }
        };

        let result = capturer.run_capture(
            audio_cfg.device_filter.as_deref(),
            Arc::clone(&stop_flag),
            &mut on_chunk,
        );

        capture_done.store(true, Ordering::SeqCst);
        hub.wake_audio_watchers();
        if let Some(h) = watcher {
            let _ = h.join();
        }

        if hub.is_shutdown() {
            break;
        }

        match result {
            Ok(CaptureStopReason::Stopped) => {
                debug!("audio capture stopped cleanly (idle, muted, or paused)");
            }
            Ok(CaptureStopReason::DeviceChanged) => {
                debug!("audio playback device changed; re-opening loopback");
                hub.sleep_audio_interruptible(DEVICE_SWITCH_DELAY);
            }
            Err(err) => {
                warn!("WASAPI loopback capture error (will retry): {err}");
                hub.notify_audio_unavailable(format!("PC audio capture unavailable: {err}"));
                hub.sleep_audio_interruptible(RETRY_INTERVAL);
            }
        }
    }

    info!("audio supervisor thread exited cleanly");
}
