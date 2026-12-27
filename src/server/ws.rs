use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use tracing::{debug, warn};

use crate::protocol::{ClientMessage, ErrorCode, ServerMessage, TransportMode};
use crate::server::hub::{ControlToggleError, Hub, InputDispatchResult, ViewerGuard};
use crate::server::webrtc::{WebRtcSession, start_webrtc_session};

const MAX_IN_FLIGHT: usize = 3;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const IDLE_DISCONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const IN_FLIGHT_STALE_TIMEOUT: Duration = Duration::from_secs(3);
const READONLY_ERR_COOLDOWN: Duration = Duration::from_secs(2);

/// RTT-driven adaptive quality and FPS controller (used in JPEG fallback mode).
/// Steps down when smoothed RTT > 250ms for >= 2s; steps back up when < 100ms for >= 5s.
#[derive(Debug, Clone)]
pub struct AdaptiveController {
    target_quality: u8,
    target_fps: u32,
    level: u8, // 0 = full target, 1 = medium degrade, 2 = low degrade
    smoothed_rtt_ms: f64,
    high_rtt_since: Option<Instant>,
    low_rtt_since: Option<Instant>,
}

impl AdaptiveController {
    pub fn new(target_quality: u8, target_fps: u32) -> Self {
        Self {
            target_quality,
            target_fps,
            level: 0,
            smoothed_rtt_ms: 0.0,
            high_rtt_since: None,
            low_rtt_since: None,
        }
    }

    pub fn set_user_targets(&mut self, quality: Option<u8>, fps: Option<u32>) {
        if let Some(q) = quality {
            self.target_quality = q.clamp(10, 95);
        }
        if let Some(f) = fps {
            self.target_fps = f.clamp(1, 60);
        }
        self.level = 0;
        self.high_rtt_since = None;
        self.low_rtt_since = None;
    }

    pub fn effective_params(&self) -> (u8, u32) {
        match self.level {
            0 => (self.target_quality, self.target_fps),
            1 => (self.target_quality.min(55), self.target_fps.min(20)),
            _ => (self.target_quality.min(40), self.target_fps.min(15)),
        }
    }

    /// Feeds a new RTT measurement in milliseconds. Returns `Some((quality, fps))` if the
    /// degradation level changed and the pipeline should be updated.
    pub fn record_rtt(&mut self, rtt_ms: f64, now: Instant) -> Option<(u8, u32)> {
        if !rtt_ms.is_finite() || rtt_ms < 0.0 {
            return None;
        }
        if self.smoothed_rtt_ms == 0.0 {
            self.smoothed_rtt_ms = rtt_ms;
        } else {
            self.smoothed_rtt_ms = self.smoothed_rtt_ms * 0.7 + rtt_ms * 0.3;
        }

        if self.smoothed_rtt_ms > 250.0 {
            self.low_rtt_since = None;
            let since = *self.high_rtt_since.get_or_insert(now);
            if self.level < 2 && now.duration_since(since) >= Duration::from_secs(2) {
                self.level += 1;
                self.high_rtt_since = Some(now);
                return Some(self.effective_params());
            }
        } else if self.smoothed_rtt_ms < 100.0 {
            self.high_rtt_since = None;
            let since = *self.low_rtt_since.get_or_insert(now);
            if self.level > 0 && now.duration_since(since) >= Duration::from_secs(5) {
                self.level -= 1;
                self.low_rtt_since = Some(now);
                return Some(self.effective_params());
            }
        } else {
            self.high_rtt_since = None;
            self.low_rtt_since = None;
        }

        None
    }
}

pub async fn handle_socket(socket: WebSocket, hub: Arc<Hub>, guard: ViewerGuard) {
    let (mut ws_tx, mut ws_rx) = socket.split();

    let mut frame_rx = hub.subscribe_frames();
    let mut control_rx = hub.subscribe_control();
    let mut kick_rx = hub.subscribe_kick();
    let mut shutdown_rx = hub.subscribe_shutdown();

    let initial_cfg = hub.current_config();
    let mut adaptive = AdaptiveController::new(initial_cfg.quality, initial_cfg.max_fps);
    let mut active_webrtc: Option<WebRtcSession> = None;

    // Send initial stream metadata and host status immediately upon connect.
    if send_json(&mut ws_tx, &hub.stream_meta_message())
        .await
        .is_err()
    {
        return;
    }
    if send_json(&mut ws_tx, &hub.host_status_message())
        .await
        .is_err()
    {
        return;
    }

    let mut in_flight: VecDeque<(u32, Instant)> = VecDeque::with_capacity(MAX_IN_FLIGHT + 1);
    let mut last_sent_frame_id: u32 = 0;
    let mut last_client_activity = Instant::now();
    let mut last_readonly_err: Option<Instant> = None;
    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // If starting in JPEG mode and a cached frame is already available, send it right away.
    if guard.transport() == TransportMode::Jpeg {
        let initial_frame = frame_rx.borrow_and_update().clone();
        if let Some(frame) = initial_frame {
            if ws_tx
                .send(Message::Binary(frame.wire_bytes.clone()))
                .await
                .is_ok()
            {
                last_sent_frame_id = frame.frame_id;
                in_flight.push_back((frame.frame_id, Instant::now()));
            } else {
                return;
            }
        }
    }

    loop {
        // Expire stuck in-flight entries so a lost Ack never permanently stalls JPEG streaming.
        let now = Instant::now();
        while let Some((_, sent_at)) = in_flight.front() {
            if now.duration_since(*sent_at) > IN_FLIGHT_STALE_TIMEOUT {
                in_flight.pop_front();
            } else {
                break;
            }
        }

        let jpeg_active = guard.transport() == TransportMode::Jpeg;
        let can_send_frame = jpeg_active && in_flight.len() < MAX_IN_FLIGHT;

        tokio::select! {
            biased;

            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    let _ = ws_tx.send(Message::Close(Some(CloseFrame {
                        code: 1001,
                        reason: "Server shutting down".into(),
                    }))).await;
                    break;
                }
            }

            _ = kick_rx.changed() => {
                drop(active_webrtc.take());
                let _ = send_json(&mut ws_tx, &ServerMessage::Error {
                    code: ErrorCode::Kicked,
                    message: "Disconnected by host".to_string(),
                }).await;
                let _ = ws_tx.send(Message::Close(Some(CloseFrame {
                    code: 4001,
                    reason: "Kicked by host".into(),
                }))).await;
                break;
            }

            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        last_client_activity = Instant::now();
                        match serde_json::from_str::<ClientMessage>(&text) {
                            Ok(msg) => {
                                match msg {
                                    ClientMessage::Ack { frame_id } => {
                                        let ack_now = Instant::now();
                                        let mut measured_rtt = None;
                                        while let Some((fid, sent_at)) = in_flight.front().copied() {
                                            if fid <= frame_id || frame_id.wrapping_sub(fid) < 1000 {
                                                in_flight.pop_front();
                                                if fid == frame_id {
                                                    measured_rtt = Some(ack_now.duration_since(sent_at).as_secs_f64() * 1000.0);
                                                }
                                            } else {
                                                break;
                                            }
                                        }
                                        if let Some(rtt_ms) = measured_rtt
                                            && let Some((q, fps)) = adaptive.record_rtt(rtt_ms, ack_now)
                                        {
                                            debug!(rtt_ms, q, fps, "adaptive quality adjusted");
                                            hub.apply_adaptive_quality(q, fps);
                                        }
                                        if guard.transport() == TransportMode::Jpeg
                                            && in_flight.len() < MAX_IN_FLIGHT
                                        {
                                            let next_frame = frame_rx.borrow_and_update().clone();
                                            if let Some(frame) = next_frame
                                                && frame.frame_id != last_sent_frame_id
                                            {
                                                if ws_tx.send(Message::Binary(frame.wire_bytes.clone())).await.is_err() {
                                                    break;
                                                }
                                                last_sent_frame_id = frame.frame_id;
                                                in_flight.push_back((frame.frame_id, Instant::now()));
                                            }
                                        }
                                    }
                                    ClientMessage::WebrtcOffer { sdp } => {
                                        if !hub.webrtc_enabled() {
                                            guard.set_transport(TransportMode::Jpeg);
                                            let _ = send_json(&mut ws_tx, &ServerMessage::Error {
                                                code: ErrorCode::WebrtcFailed,
                                                message: "WebRTC disabled on server; using JPEG".to_string(),
                                            }).await;
                                            continue;
                                        }
                                        drop(active_webrtc.take());
                                        match start_webrtc_session(&sdp, Arc::clone(&hub), guard.handle()).await {
                                            Ok((answer_sdp, session)) => {
                                                active_webrtc = Some(session);
                                                in_flight.clear();
                                                if send_json(&mut ws_tx, &ServerMessage::WebrtcAnswer { sdp: answer_sdp }).await.is_err() {
                                                    break;
                                                }
                                            }
                                            Err(err) => {
                                                warn!("WebRTC SDP negotiation failed (falling back to JPEG): {err}");
                                                guard.set_transport(TransportMode::Jpeg);
                                                let _ = send_json(&mut ws_tx, &ServerMessage::Error {
                                                    code: ErrorCode::WebrtcFailed,
                                                    message: format!("WebRTC negotiation failed: {err}"),
                                                }).await;
                                            }
                                        }
                                    }
                                    ClientMessage::SetTransport { mode, reason } => {
                                        match mode {
                                            TransportMode::Jpeg => {
                                                drop(active_webrtc.take());
                                                in_flight.clear();
                                                last_sent_frame_id = 0;
                                                guard.set_transport(TransportMode::Jpeg);
                                                hub.request_keyframe();
                                                if let Some(ref why) = reason {
                                                    println!("[!] Viewer switched to JPEG: {why}");
                                                }
                                            }
                                            TransportMode::Webrtc => {
                                                if hub.webrtc_enabled() {
                                                    guard.set_transport(TransportMode::Webrtc);
                                                } else {
                                                    let _ = send_json(&mut ws_tx, &ServerMessage::Error {
                                                        code: ErrorCode::WebrtcFailed,
                                                        message: "WebRTC disabled on server".to_string(),
                                                    }).await;
                                                }
                                            }
                                        }
                                    }
                                    ClientMessage::SetAudio { enabled } => {
                                        if let Err(msg) = guard.set_audio(enabled) {
                                            let _ = send_json(&mut ws_tx, &ServerMessage::Error {
                                                code: ErrorCode::AudioUnavailable,
                                                message: msg.to_string(),
                                            }).await;
                                        }
                                    }
                                    ClientMessage::SetControl { enabled } => {
                                        if let Err(err) = guard.set_control(enabled) {
                                            let (code, message) = match err {
                                                ControlToggleError::LockedByHost => (
                                                    ErrorCode::ReadOnlyMode,
                                                    "Remote control is locked on the host PC".to_string(),
                                                ),
                                                ControlToggleError::BusyByOtherViewer => (
                                                    ErrorCode::ControlBusy,
                                                    "Another viewer currently controls the host PC".to_string(),
                                                ),
                                            };
                                            let _ = send_json(&mut ws_tx, &ServerMessage::Error {
                                                code,
                                                message,
                                            }).await;
                                        }
                                    }
                                    ClientMessage::Ping { client_ts } => {
                                        let (server_fps, quality) = hub.current_telemetry();
                                        let pong = ServerMessage::Pong {
                                            client_ts,
                                            server_fps,
                                            quality,
                                        };
                                        if send_json(&mut ws_tx, &pong).await.is_err() {
                                            break;
                                        }
                                    }
                                    ClientMessage::SetConfig { max_height, max_fps, quality, monitor_id } => {
                                        match hub.apply_client_config(max_height, max_fps, quality, monitor_id) {
                                            Ok(()) => {
                                                adaptive.set_user_targets(quality, max_fps);
                                            }
                                            Err(reason) => {
                                                let err = ServerMessage::Error {
                                                    code: ErrorCode::InvalidConfig,
                                                    message: reason,
                                                };
                                                if send_json(&mut ws_tx, &err).await.is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    ClientMessage::InputEvent { payload } => {
                                        if hub.dispatch_input(
                                            guard.id(),
                                            guard.is_control_active(),
                                            payload,
                                        ) == InputDispatchResult::ReadOnly
                                        {
                                            let now = Instant::now();
                                            let should_notify = last_readonly_err
                                                .map(|t| now.duration_since(t) >= READONLY_ERR_COOLDOWN)
                                                .unwrap_or(true);
                                            if should_notify {
                                                last_readonly_err = Some(now);
                                                let err = ServerMessage::Error {
                                                    code: ErrorCode::ReadOnlyMode,
                                                    message: "Remote input is disabled in view-only mode".to_string(),
                                                };
                                                if send_json(&mut ws_tx, &err).await.is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            Err(err) => {
                                warn!("invalid client control JSON: {err}");
                                let _ = send_json(&mut ws_tx, &ServerMessage::Error {
                                    code: ErrorCode::InvalidConfig,
                                    message: "Malformed control message".to_string(),
                                }).await;
                            }
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Ping(_))) => {
                        last_client_activity = Instant::now();
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(err)) => {
                        debug!("WebSocket read error: {err}");
                        break;
                    }
                    Some(Ok(Message::Binary(_))) => {
                        last_client_activity = Instant::now();
                    }
                }
            }

            ctrl = control_rx.recv() => {
                match ctrl {
                    Ok(msg) => {
                        if matches!(
                            msg,
                            ServerMessage::Error {
                                code: ErrorCode::AudioUnavailable,
                                ..
                            }
                        ) {
                            if !guard.is_audio_active() {
                                continue;
                            }
                            // Drop listener count immediately so WASAPI stops retrying until user opts back in.
                            let _ = guard.set_audio(false);
                        }
                        if send_json(&mut ws_tx, &msg).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if send_json(&mut ws_tx, &hub.stream_meta_message()).await.is_err() {
                            break;
                        }
                        if send_json(&mut ws_tx, &hub.host_status_message()).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }

            res = frame_rx.changed(), if can_send_frame => {
                if res.is_err() {
                    break;
                }
                let maybe_frame = frame_rx.borrow_and_update().clone();
                if let Some(frame) = maybe_frame
                    && frame.frame_id != last_sent_frame_id
                {
                    if ws_tx.send(Message::Binary(frame.wire_bytes.clone())).await.is_err() {
                        break;
                    }
                    last_sent_frame_id = frame.frame_id;
                    in_flight.push_back((frame.frame_id, Instant::now()));
                }
            }

            _ = heartbeat.tick() => {
                if Instant::now().duration_since(last_client_activity) > IDLE_DISCONNECT_TIMEOUT {
                    debug!("closing unresponsive WebSocket client after heartbeat timeout");
                    let _ = ws_tx.send(Message::Close(Some(CloseFrame {
                        code: 1001,
                        reason: "Heartbeat timeout".into(),
                    }))).await;
                    break;
                }
                if ws_tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
        }
    }

    drop(active_webrtc);
}

async fn send_json(
    ws_tx: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    msg: &ServerMessage,
) -> Result<(), axum::Error> {
    let text = serde_json::to_string(msg).expect("ServerMessage serialization cannot fail");
    ws_tx.send(Message::Text(text.into())).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_controller_degrades_and_recovers() {
        let mut ctrl = AdaptiveController::new(75, 30);
        let t0 = Instant::now();

        assert_eq!(ctrl.effective_params(), (75, 30));

        assert_eq!(ctrl.record_rtt(320.0, t0), None);
        assert_eq!(
            ctrl.record_rtt(320.0, t0 + Duration::from_secs(3)),
            Some((55, 20))
        );
        assert_eq!(
            ctrl.record_rtt(320.0, t0 + Duration::from_secs(6)),
            Some((40, 15))
        );

        let mut t = t0 + Duration::from_secs(7);
        for _ in 0..8 {
            let _ = ctrl.record_rtt(30.0, t);
            t += Duration::from_millis(200);
        }
        assert_eq!(
            ctrl.record_rtt(30.0, t + Duration::from_secs(6)),
            Some((55, 20))
        );
    }
}
