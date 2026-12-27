use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, watch};
use tracing::info;

use crate::audio::{AudioConfig, OpusPacket};
use crate::capture::CaptureTarget;
use crate::encode::{EncodedFrame, H264Frame, PipelineConfig};
use crate::input::{InputDispatcher, InputInjector, default_injector};
use crate::protocol::{
    ErrorCode, HostState, InputEvent, MonitorInfo, MonitorRect, PROTOCOL_VERSION, ServerMessage,
    StreamMode, TransportMode,
};

const TRANSPORT_JPEG: u8 = 0;
const TRANSPORT_WEBRTC: u8 = 1;
const AUDIO_ERR_COOLDOWN: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct CaptureDesiredState {
    pub h264_viewers: usize,
    pub jpeg_viewers: usize,
    pub paused: bool,
    pub shutdown: bool,
    pub config: PipelineConfig,
    pub target: CaptureTarget,
    pub config_version: u64,
    pub target_version: u64,
    pub keyframe_version: u64,
}

impl CaptureDesiredState {
    pub fn active_viewers(&self) -> usize {
        self.h264_viewers + self.jpeg_viewers
    }

    pub fn should_capture(&self) -> bool {
        !self.shutdown && !self.paused && self.active_viewers() > 0
    }
}

#[derive(Debug, Clone)]
pub struct AudioDesiredState {
    pub listeners: usize,
    pub host_muted: bool,
    pub paused: bool,
    pub shutdown: bool,
}

impl AudioDesiredState {
    pub fn should_capture(&self) -> bool {
        !self.shutdown && !self.paused && !self.host_muted && self.listeners > 0
    }
}

#[derive(Debug, Clone)]
pub struct StreamSnapshot {
    pub monitors: Vec<MonitorInfo>,
    pub active_monitor_id: usize,
    pub output_width: u32,
    pub output_height: u32,
    pub host_state: HostState,
    pub host_message: Option<String>,
    pub server_fps: f32,
    pub window_mode: bool,
    pub control_enabled: bool,
    pub controller_viewer_id: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDispatchResult {
    Dispatched,
    ReadOnly,
    Ignored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlToggleError {
    LockedByHost,
    BusyByOtherViewer,
}

#[derive(Debug, Clone)]
pub struct HubConfig {
    pub max_clients: usize,
    pub initial_config: PipelineConfig,
    pub initial_target: CaptureTarget,
    pub initial_monitors: Vec<MonitorInfo>,
    pub webrtc_enabled: bool,
    pub audio_enabled: bool,
    pub audio_config: AudioConfig,
    pub candidate_ips: Vec<Ipv4Addr>,
    pub control_available: bool,
}

struct ViewerState {
    mode: AtomicU8,
    audio_active: AtomicBool,
    control_active: AtomicBool,
}

pub struct Hub {
    max_clients: usize,
    webrtc_enabled: bool,
    audio_enabled: bool,
    audio_config: AudioConfig,
    control_available: bool,
    candidate_ips: Vec<Ipv4Addr>,
    desired: Mutex<CaptureDesiredState>,
    wake_cvar: Condvar,
    audio_desired: Mutex<AudioDesiredState>,
    audio_wake_cvar: Condvar,
    last_audio_err: Mutex<Option<Instant>>,
    snapshot: Mutex<StreamSnapshot>,
    input: InputDispatcher,
    frame_tx: watch::Sender<Option<Arc<EncodedFrame>>>,
    h264_tx: broadcast::Sender<Arc<H264Frame>>,
    opus_tx: broadcast::Sender<Arc<OpusPacket>>,
    control_tx: broadcast::Sender<ServerMessage>,
    kick_tx: watch::Sender<u64>,
    shutdown_tx: watch::Sender<bool>,
    kick_seq: AtomicU64,
    next_viewer_id: AtomicU64,
}

impl Hub {
    pub fn new(cfg: HubConfig) -> Arc<Self> {
        Self::with_injector(cfg, default_injector())
    }

    pub fn with_injector(cfg: HubConfig, injector: Box<dyn InputInjector>) -> Arc<Self> {
        let HubConfig {
            max_clients,
            initial_config,
            initial_target,
            initial_monitors,
            webrtc_enabled,
            audio_enabled,
            audio_config,
            candidate_ips,
            control_available,
        } = cfg;
        let effective_audio = webrtc_enabled && audio_enabled;
        let window_mode = matches!(initial_target, CaptureTarget::Window(_));
        let effective_control = control_available && !window_mode;
        let active_monitor_id = match initial_target {
            CaptureTarget::Monitor(id) => id,
            CaptureTarget::Window(_) => 0,
        };
        let (output_width, output_height) = initial_monitors
            .get(active_monitor_id)
            .map(|m| {
                crate::encode::fit_dimensions(
                    m.width,
                    m.height,
                    initial_config.max_width,
                    initial_config.max_height,
                )
            })
            .unwrap_or((1280, 720));

        let (frame_tx, _) = watch::channel(None);
        let (h264_tx, _) = broadcast::channel(16);
        let (opus_tx, _) = broadcast::channel(64);
        let (control_tx, _) = broadcast::channel(64);
        let (kick_tx, _) = watch::channel(0u64);
        let (shutdown_tx, _) = watch::channel(false);

        let blocked_control_tx = control_tx.clone();
        let last_blocked_notice = Mutex::new(Option::<Instant>::None);
        let on_uipi_blocked: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let now = Instant::now();
            let mut last = last_blocked_notice.lock().unwrap();
            let should_send = last
                .map(|t| now.duration_since(t) >= std::time::Duration::from_secs(3))
                .unwrap_or(true);
            if should_send {
                *last = Some(now);
                let _ = blocked_control_tx.send(ServerMessage::Error {
                    code: ErrorCode::InputBlocked,
                    message: "Input blocked by Windows (elevated window in focus). Run lanview as Administrator to control it.".to_string(),
                });
            }
        });

        Arc::new(Self {
            max_clients: max_clients.max(1),
            webrtc_enabled,
            audio_enabled: effective_audio,
            audio_config,
            control_available: effective_control,
            candidate_ips,
            desired: Mutex::new(CaptureDesiredState {
                h264_viewers: 0,
                jpeg_viewers: 0,
                paused: false,
                shutdown: false,
                config: initial_config,
                target: initial_target,
                config_version: 1,
                target_version: 1,
                keyframe_version: 1,
            }),
            wake_cvar: Condvar::new(),
            audio_desired: Mutex::new(AudioDesiredState {
                listeners: 0,
                host_muted: false,
                paused: false,
                shutdown: false,
            }),
            audio_wake_cvar: Condvar::new(),
            last_audio_err: Mutex::new(None),
            snapshot: Mutex::new(StreamSnapshot {
                monitors: initial_monitors,
                active_monitor_id,
                output_width,
                output_height,
                host_state: HostState::Active,
                host_message: None,
                server_fps: 0.0,
                window_mode,
                control_enabled: effective_control,
                controller_viewer_id: None,
            }),
            input: InputDispatcher::spawn(injector, Some(on_uipi_blocked)),
            frame_tx,
            h264_tx,
            opus_tx,
            control_tx,
            kick_tx,
            shutdown_tx,
            kick_seq: AtomicU64::new(0),
            next_viewer_id: AtomicU64::new(0),
        })
    }

    pub fn max_clients(&self) -> usize {
        self.max_clients
    }

    pub fn webrtc_enabled(&self) -> bool {
        self.webrtc_enabled
    }

    pub fn audio_enabled(&self) -> bool {
        self.audio_enabled
    }

    pub fn audio_config(&self) -> AudioConfig {
        self.audio_config.clone()
    }

    pub fn is_audio_muted(&self) -> bool {
        self.audio_desired.lock().unwrap().host_muted
    }

    pub fn candidate_ips(&self) -> Vec<Ipv4Addr> {
        self.candidate_ips.clone()
    }

    /// Atomically reserves a viewer slot or returns the current active count if full.
    pub fn try_acquire_viewer(
        self: &Arc<Self>,
        peer_ip: IpAddr,
        user_agent: String,
    ) -> Result<ViewerGuard, usize> {
        let initial_mode = if self.webrtc_enabled {
            TransportMode::Webrtc
        } else {
            TransportMode::Jpeg
        };

        let mut st = self.desired.lock().unwrap();
        let active_now = st.active_viewers();
        if st.shutdown || active_now >= self.max_clients {
            return Err(active_now);
        }
        match initial_mode {
            TransportMode::Webrtc => st.h264_viewers += 1,
            TransportMode::Jpeg => st.jpeg_viewers += 1,
        }
        st.keyframe_version = st.keyframe_version.wrapping_add(1);
        let active = st.active_viewers();
        drop(st);
        self.wake_cvar.notify_all();

        let viewer_id = self.next_viewer_id.fetch_add(1, Ordering::SeqCst) + 1;

        let short_ua = shorten_ua(&user_agent);
        println!(
            "[+] Connected: {peer_ip} ({active}/{} active) [{short_ua}]",
            self.max_clients
        );
        info!(%peer_ip, viewer_id, active, max = self.max_clients, "viewer connected");

        let state = Arc::new(ViewerState {
            mode: AtomicU8::new(encode_transport(initial_mode)),
            audio_active: AtomicBool::new(false),
            control_active: AtomicBool::new(false),
        });
        Ok(ViewerGuard {
            hub: Arc::clone(self),
            viewer_id,
            peer_ip,
            state,
        })
    }

    fn host_control_allowed(&self, snap: &StreamSnapshot) -> bool {
        self.control_available && snap.control_enabled && !snap.window_mode
    }

    fn switch_viewer_transport(&self, state: &ViewerState, target: TransportMode) {
        if target == TransportMode::Jpeg {
            self.set_viewer_audio(state, false);
        }
        let target_u8 = encode_transport(target);
        let mut st = self.desired.lock().unwrap();
        let prev_u8 = state.mode.swap(target_u8, Ordering::SeqCst);
        if prev_u8 == target_u8 {
            return;
        }
        if prev_u8 == TRANSPORT_WEBRTC {
            st.h264_viewers = st.h264_viewers.saturating_sub(1);
            st.jpeg_viewers += 1;
        } else {
            st.jpeg_viewers = st.jpeg_viewers.saturating_sub(1);
            st.h264_viewers += 1;
        }
        st.keyframe_version = st.keyframe_version.wrapping_add(1);
        drop(st);
        self.wake_cvar.notify_all();
    }

    fn set_viewer_audio(&self, state: &ViewerState, enabled: bool) {
        let effective = enabled && self.audio_enabled;
        let mut ast = self.audio_desired.lock().unwrap();
        let prev = state.audio_active.swap(effective, Ordering::SeqCst);
        if prev == effective {
            return;
        }
        if effective {
            ast.listeners += 1;
        } else {
            ast.listeners = ast.listeners.saturating_sub(1);
        }
        drop(ast);
        self.audio_wake_cvar.notify_all();
    }

    fn set_viewer_control(
        &self,
        viewer_id: u64,
        state: &ViewerState,
        enabled: bool,
    ) -> Result<(), ControlToggleError> {
        if enabled {
            let mut snap = self.snapshot.lock().unwrap();
            if !self.host_control_allowed(&snap) {
                state.control_active.store(false, Ordering::SeqCst);
                return Err(ControlToggleError::LockedByHost);
            }
            if snap.controller_viewer_id.is_some() && snap.controller_viewer_id != Some(viewer_id) {
                state.control_active.store(false, Ordering::SeqCst);
                return Err(ControlToggleError::BusyByOtherViewer);
            }
            snap.controller_viewer_id = Some(viewer_id);
            state.control_active.store(true, Ordering::SeqCst);
            Ok(())
        } else {
            state.control_active.store(false, Ordering::SeqCst);
            let release_rect = {
                let mut snap = self.snapshot.lock().unwrap();
                if snap.controller_viewer_id == Some(viewer_id) {
                    snap.controller_viewer_id = None;
                    Some(active_monitor_rect(&snap))
                } else {
                    None
                }
            };
            if let Some(rect) = release_rect {
                self.input.release_all(rect);
            }
            Ok(())
        }
    }

    fn release_viewer(&self, viewer_id: u64, peer_ip: IpAddr, state: &ViewerState) {
        self.set_viewer_audio(state, false);
        let _ = self.set_viewer_control(viewer_id, state, false);

        let mut st = self.desired.lock().unwrap();
        let cur = state.mode.load(Ordering::SeqCst);
        if cur == TRANSPORT_WEBRTC {
            st.h264_viewers = st.h264_viewers.saturating_sub(1);
        } else {
            st.jpeg_viewers = st.jpeg_viewers.saturating_sub(1);
        }
        let active = st.active_viewers();
        drop(st);
        self.wake_cvar.notify_all();

        println!(
            "[-] Disconnected: {peer_ip} ({active}/{} active)",
            self.max_clients
        );
        info!(%peer_ip, viewer_id, active, max = self.max_clients, "viewer disconnected");
    }

    pub fn dispatch_input(
        &self,
        viewer_id: u64,
        viewer_control_active: bool,
        event: InputEvent,
    ) -> InputDispatchResult {
        let target_rect = {
            let mut snap = self.snapshot.lock().unwrap();
            if !self.host_control_allowed(&snap) {
                return InputDispatchResult::ReadOnly;
            }
            if !viewer_control_active {
                return InputDispatchResult::Ignored;
            }
            if snap.host_state != HostState::Active {
                return InputDispatchResult::Ignored;
            }
            if snap.controller_viewer_id.is_none() {
                snap.controller_viewer_id = Some(viewer_id);
            }
            if snap.controller_viewer_id != Some(viewer_id) {
                return InputDispatchResult::Ignored;
            }
            active_monitor_rect(&snap)
        };
        self.input.dispatch(event, target_rect);
        InputDispatchResult::Dispatched
    }

    pub fn is_control_enabled(&self) -> bool {
        let snap = self.snapshot.lock().unwrap();
        self.host_control_allowed(&snap)
    }

    /// Toggles remote input control (`c` hotkey). Returns `None` if disabled via `--no-control` or `--window`.
    pub fn toggle_control(&self) -> Option<bool> {
        if !self.control_available {
            return None;
        }
        let (enabled, release_rect, meta) = {
            let mut snap = self.snapshot.lock().unwrap();
            if snap.window_mode {
                return None;
            }
            snap.control_enabled = !snap.control_enabled;
            let release_rect = if !snap.control_enabled {
                Some(active_monitor_rect(&snap))
            } else {
                None
            };
            let meta = self.build_meta(&snap);
            (snap.control_enabled, release_rect, meta)
        };
        if let Some(rect) = release_rect {
            self.input.release_all(rect);
        }
        let _ = self.control_tx.send(meta);
        Some(enabled)
    }

    fn release_all_input(&self) {
        let rect = {
            let snap = self.snapshot.lock().unwrap();
            active_monitor_rect(&snap)
        };
        self.input.release_all(rect);
    }

    pub fn subscribe_frames(&self) -> watch::Receiver<Option<Arc<EncodedFrame>>> {
        self.frame_tx.subscribe()
    }

    pub fn subscribe_h264(&self) -> broadcast::Receiver<Arc<H264Frame>> {
        self.h264_tx.subscribe()
    }

    pub fn subscribe_opus(&self) -> broadcast::Receiver<Arc<OpusPacket>> {
        self.opus_tx.subscribe()
    }

    pub fn publish_opus_packet(&self, packet: Arc<OpusPacket>) {
        let _ = self.opus_tx.send(packet);
    }

    pub fn notify_audio_unavailable(&self, message: String) {
        let now = Instant::now();
        let should_send = {
            let mut last = self.last_audio_err.lock().unwrap();
            let ok = last
                .map(|t| now.duration_since(t) >= AUDIO_ERR_COOLDOWN)
                .unwrap_or(true);
            if ok {
                *last = Some(now);
            }
            ok
        };
        if should_send {
            let _ = self.control_tx.send(ServerMessage::Error {
                code: ErrorCode::AudioUnavailable,
                message,
            });
        }
    }

    /// Toggles live host audio mute (`a` hotkey). Returns `None` if audio is disabled.
    pub fn toggle_audio_mute(&self) -> Option<bool> {
        if !self.audio_enabled {
            return None;
        }
        let muted = {
            let mut ast = self.audio_desired.lock().unwrap();
            ast.host_muted = !ast.host_muted;
            ast.host_muted
        };
        self.audio_wake_cvar.notify_all();
        let _ = self.control_tx.send(self.stream_meta_message());
        Some(muted)
    }

    pub fn wait_until_audio_active_or_shutdown(&self) -> AudioDesiredState {
        let mut ast = self.audio_desired.lock().unwrap();
        while !ast.should_capture() && !ast.shutdown {
            ast = self.audio_wake_cvar.wait(ast).unwrap();
        }
        ast.clone()
    }

    pub fn wait_for_audio_change_timeout(&self, timeout: Duration) -> AudioDesiredState {
        let ast = self.audio_desired.lock().unwrap();
        let (ast, _) = self.audio_wake_cvar.wait_timeout(ast, timeout).unwrap();
        ast.clone()
    }

    pub fn wake_audio_watchers(&self) {
        self.audio_wake_cvar.notify_all();
    }

    pub fn sleep_audio_interruptible(&self, dur: Duration) {
        let deadline = Instant::now() + dur;
        let mut ast = self.audio_desired.lock().unwrap();
        while !ast.shutdown && ast.should_capture() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (new_ast, res) = self
                .audio_wake_cvar
                .wait_timeout(ast, deadline - now)
                .unwrap();
            ast = new_ast;
            if res.timed_out() {
                break;
            }
        }
    }

    #[cfg(test)]
    pub fn audio_desired_state(&self) -> AudioDesiredState {
        self.audio_desired.lock().unwrap().clone()
    }

    pub fn subscribe_control(&self) -> broadcast::Receiver<ServerMessage> {
        self.control_tx.subscribe()
    }

    pub fn subscribe_kick(&self) -> watch::Receiver<u64> {
        self.kick_tx.subscribe()
    }

    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub fn request_keyframe(&self) {
        let mut st = self.desired.lock().unwrap();
        st.keyframe_version = st.keyframe_version.wrapping_add(1);
        drop(st);
        self.wake_cvar.notify_all();
    }

    pub fn publish_frame(&self, frame: Arc<EncodedFrame>, server_fps: f32) {
        let dims_changed = self.update_output_dims(frame.width, frame.height, server_fps);
        let _ = self.frame_tx.send(Some(frame));
        if dims_changed {
            let _ = self.control_tx.send(self.stream_meta_message());
        }
    }

    pub fn publish_h264_frame(&self, frame: Arc<H264Frame>, server_fps: f32) {
        let dims_changed = self.update_output_dims(frame.width, frame.height, server_fps);
        let _ = self.h264_tx.send(frame);
        if dims_changed {
            let _ = self.control_tx.send(self.stream_meta_message());
        }
    }

    fn update_output_dims(&self, width: u32, height: u32, server_fps: f32) -> bool {
        let mut snap = self.snapshot.lock().unwrap();
        snap.server_fps = server_fps;
        if snap.output_width != width || snap.output_height != height {
            snap.output_width = width;
            snap.output_height = height;
            true
        } else {
            false
        }
    }

    pub fn clear_cached_frame(&self) {
        let _ = self.frame_tx.send(None);
    }

    pub fn update_monitors(&self, monitors: Vec<MonitorInfo>, active_monitor_id: usize) {
        let meta = {
            let mut snap = self.snapshot.lock().unwrap();
            snap.monitors = monitors;
            snap.active_monitor_id = active_monitor_id;
            self.build_meta(&snap)
        };
        let _ = self.control_tx.send(meta);
    }

    pub fn set_host_status(&self, state: HostState, message: Option<String>) {
        let release_rect = {
            let mut snap = self.snapshot.lock().unwrap();
            if snap.host_state == state && snap.host_message == message {
                return;
            }
            snap.host_state = state;
            snap.host_message = message.clone();
            if state != HostState::Active {
                snap.server_fps = 0.0;
                Some(active_monitor_rect(&snap))
            } else {
                None
            }
        };
        if let Some(rect) = release_rect {
            self.input.release_all(rect);
        }
        let _ = self
            .control_tx
            .send(ServerMessage::HostStatus { state, message });
    }

    pub fn stream_meta_message(&self) -> ServerMessage {
        let snap = self.snapshot.lock().unwrap();
        self.build_meta(&snap)
    }

    pub fn host_status_message(&self) -> ServerMessage {
        let snap = self.snapshot.lock().unwrap();
        ServerMessage::HostStatus {
            state: snap.host_state,
            message: snap.host_message.clone(),
        }
    }

    pub fn current_telemetry(&self) -> (f32, u8) {
        let fps = self.snapshot.lock().unwrap().server_fps;
        let quality = self.desired.lock().unwrap().config.quality;
        (fps, quality)
    }

    pub fn current_config(&self) -> PipelineConfig {
        self.desired.lock().unwrap().config
    }

    #[cfg(test)]
    pub fn desired_state(&self) -> CaptureDesiredState {
        self.desired.lock().unwrap().clone()
    }

    /// Blocks the capture OS thread until capture should start or shutdown is requested.
    pub fn wait_until_active_or_shutdown(&self) -> CaptureDesiredState {
        let mut st = self.desired.lock().unwrap();
        while !st.should_capture() && !st.shutdown {
            st = self.wake_cvar.wait(st).unwrap();
        }
        st.clone()
    }

    /// Waits up to `timeout` for a control change (pause, disconnect, monitor switch, shutdown).
    pub fn wait_for_change_timeout(&self, timeout: std::time::Duration) -> CaptureDesiredState {
        let st = self.desired.lock().unwrap();
        let (st, _) = self.wake_cvar.wait_timeout(st, timeout).unwrap();
        st.clone()
    }

    /// Applies client-requested pipeline settings (`SetConfig`).
    pub fn apply_client_config(
        &self,
        max_height: Option<u32>,
        max_fps: Option<u32>,
        quality: Option<u8>,
        monitor_id: Option<usize>,
    ) -> Result<(), String> {
        if let Some(h) = max_height
            && !(240..=2160).contains(&h)
        {
            return Err(format!("max_height must be in 240..=2160, got {h}"));
        }
        if let Some(fps) = max_fps
            && !(1..=60).contains(&fps)
        {
            return Err(format!("max_fps must be in 1..=60, got {fps}"));
        }
        if let Some(q) = quality
            && !(10..=95).contains(&q)
        {
            return Err(format!("quality must be in 10..=95, got {q}"));
        }

        let monitor_switch = if let Some(mid) = monitor_id {
            let snap = self.snapshot.lock().unwrap();
            if snap.window_mode {
                return Err("monitor switching is disabled in --window mode".to_string());
            }
            if !snap.monitors.is_empty() && mid >= snap.monitors.len() {
                return Err(format!("invalid monitor_id {mid}"));
            }
            Some(mid)
        } else {
            None
        };

        let mut st = self.desired.lock().unwrap();
        let mut changed = false;

        if let Some(h) = max_height
            && st.config.max_height != h
        {
            st.config.max_height = h;
            st.config.max_width = st.config.max_width.max((h * 16 / 9).min(3840));
            changed = true;
        }
        if let Some(fps) = max_fps
            && st.config.max_fps != fps
        {
            st.config.max_fps = fps;
            changed = true;
        }
        if let Some(q) = quality
            && st.config.quality != q
        {
            st.config.quality = q;
            changed = true;
        }
        if changed {
            st.config_version = st.config_version.wrapping_add(1);
            st.keyframe_version = st.keyframe_version.wrapping_add(1);
        }

        if let Some(mid) = monitor_switch
            && st.target != CaptureTarget::Monitor(mid)
        {
            st.target = CaptureTarget::Monitor(mid);
            st.target_version = st.target_version.wrapping_add(1);
            st.keyframe_version = st.keyframe_version.wrapping_add(1);
            drop(st);
            {
                let mut snap = self.snapshot.lock().unwrap();
                snap.active_monitor_id = mid;
            }
            self.wake_cvar.notify_all();
            let _ = self.control_tx.send(self.stream_meta_message());
            return Ok(());
        }

        drop(st);
        if changed {
            self.wake_cvar.notify_all();
        }
        Ok(())
    }

    /// Applies adaptive quality/FPS adjustment without touching target monitor or resolution.
    pub fn apply_adaptive_quality(&self, quality: u8, max_fps: u32) {
        let mut st = self.desired.lock().unwrap();
        let q = quality.clamp(10, 95);
        let fps = max_fps.clamp(1, 60);
        if st.config.quality != q || st.config.max_fps != fps {
            st.config.quality = q;
            st.config.max_fps = fps;
            st.config_version = st.config_version.wrapping_add(1);
            drop(st);
            self.wake_cvar.notify_all();
        }
    }

    /// Toggles host pause state (`p` hotkey). Returns the new paused flag.
    pub fn toggle_pause(&self) -> bool {
        let paused = {
            let mut st = self.desired.lock().unwrap();
            st.paused = !st.paused;
            if !st.paused {
                st.keyframe_version = st.keyframe_version.wrapping_add(1);
            }
            st.paused
        };
        if paused {
            self.release_all_input();
            self.clear_cached_frame();
            self.set_host_status(
                HostState::Paused,
                Some("Stream paused by host".to_string()),
            );
        } else {
            self.set_host_status(HostState::Active, None);
        }
        {
            let mut ast = self.audio_desired.lock().unwrap();
            ast.paused = paused;
        }
        self.wake_cvar.notify_all();
        self.audio_wake_cvar.notify_all();
        paused
    }

    /// Kicks all connected viewers (`k` hotkey).
    pub fn kick_all(&self) {
        self.release_all_input();
        let next = self.kick_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.kick_tx.send(next);
        self.clear_cached_frame();
        self.audio_wake_cvar.notify_all();
    }

    /// Signals graceful shutdown across all WebSockets and capture threads (`q` / Ctrl+C).
    pub fn trigger_shutdown(&self) {
        self.input.shutdown();
        {
            let mut st = self.desired.lock().unwrap();
            st.shutdown = true;
        }
        {
            let mut ast = self.audio_desired.lock().unwrap();
            ast.shutdown = true;
        }
        let _ = self.shutdown_tx.send(true);
        self.wake_cvar.notify_all();
        self.audio_wake_cvar.notify_all();
    }

    pub fn is_shutdown(&self) -> bool {
        self.desired.lock().unwrap().shutdown
    }

    /// Sleeps up to `dur` on the capture thread, waking early if shutdown or idle happens.
    pub fn sleep_interruptible(&self, dur: std::time::Duration) {
        let deadline = Instant::now() + dur;
        let mut st = self.desired.lock().unwrap();
        while !st.shutdown && st.should_capture() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (new_st, res) = self.wake_cvar.wait_timeout(st, deadline - now).unwrap();
            st = new_st;
            if res.timed_out() {
                break;
            }
        }
    }

    fn build_meta(&self, snap: &StreamSnapshot) -> ServerMessage {
        let mode = if self.host_control_allowed(snap) {
            StreamMode::Control
        } else {
            StreamMode::ViewOnly
        };
        ServerMessage::StreamMeta {
            protocol_version: PROTOCOL_VERSION,
            mode,
            control_available: self.control_available,
            webrtc_enabled: self.webrtc_enabled,
            audio_enabled: self.audio_enabled,
            audio_muted: self.is_audio_muted(),
            active_monitor_id: snap.active_monitor_id,
            width: snap.output_width,
            height: snap.output_height,
            monitors: snap.monitors.clone(),
        }
    }
}

fn active_monitor_rect(snap: &StreamSnapshot) -> MonitorRect {
    snap.monitors
        .get(snap.active_monitor_id)
        .map(|m| {
            m.rect.unwrap_or(MonitorRect {
                left: 0,
                top: 0,
                right: m.width as i32,
                bottom: m.height as i32,
            })
        })
        .unwrap_or(MonitorRect {
            left: 0,
            top: 0,
            right: snap.output_width.max(1) as i32,
            bottom: snap.output_height.max(1) as i32,
        })
}

#[derive(Clone)]
pub struct ViewerHandle {
    hub: Arc<Hub>,
    state: Arc<ViewerState>,
}

impl ViewerHandle {
    pub fn set_transport(&self, mode: TransportMode) {
        self.hub.switch_viewer_transport(&self.state, mode);
    }

    pub fn is_audio_active(&self) -> bool {
        self.state.audio_active.load(Ordering::Relaxed)
    }
}

pub struct ViewerGuard {
    hub: Arc<Hub>,
    viewer_id: u64,
    peer_ip: IpAddr,
    state: Arc<ViewerState>,
}

impl ViewerGuard {
    pub fn id(&self) -> u64 {
        self.viewer_id
    }

    pub fn handle(&self) -> ViewerHandle {
        ViewerHandle {
            hub: Arc::clone(&self.hub),
            state: Arc::clone(&self.state),
        }
    }

    pub fn transport(&self) -> TransportMode {
        decode_transport(self.state.mode.load(Ordering::SeqCst))
    }

    pub fn set_transport(&self, mode: TransportMode) {
        self.hub.switch_viewer_transport(&self.state, mode);
    }

    pub fn is_audio_active(&self) -> bool {
        self.state.audio_active.load(Ordering::Relaxed)
    }

    pub fn set_audio(&self, enabled: bool) -> Result<(), &'static str> {
        if enabled {
            if !self.hub.audio_enabled() {
                return Err("Audio is disabled on the host");
            }
            if self.transport() != TransportMode::Webrtc {
                return Err("Audio requires H.264 / WebRTC mode");
            }
        }
        self.hub.set_viewer_audio(&self.state, enabled);
        Ok(())
    }

    pub fn set_control(&self, enabled: bool) -> Result<(), ControlToggleError> {
        self.hub
            .set_viewer_control(self.viewer_id, &self.state, enabled)
    }

    pub fn is_control_active(&self) -> bool {
        self.state.control_active.load(Ordering::Relaxed)
    }
}

impl Drop for ViewerGuard {
    fn drop(&mut self) {
        self.hub
            .release_viewer(self.viewer_id, self.peer_ip, &self.state);
    }
}

fn encode_transport(mode: TransportMode) -> u8 {
    match mode {
        TransportMode::Jpeg => TRANSPORT_JPEG,
        TransportMode::Webrtc => TRANSPORT_WEBRTC,
    }
}

fn decode_transport(v: u8) -> TransportMode {
    if v == TRANSPORT_WEBRTC {
        TransportMode::Webrtc
    } else {
        TransportMode::Jpeg
    }
}

fn shorten_ua(ua: &str) -> String {
    let trimmed = ua.trim();
    if trimmed.is_empty() {
        return "unknown".to_string();
    }
    if trimmed.contains("iPhone") {
        "iPhone Safari".to_string()
    } else if trimmed.contains("iPad") {
        "iPad Safari".to_string()
    } else if trimmed.contains("Android") {
        "Android Browser".to_string()
    } else if trimmed.len() > 36 {
        format!("{}...", &trimmed[..36])
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::MouseButton;
    use axum::body::Bytes;
    use std::net::Ipv4Addr;

    struct NullInjector;
    impl InputInjector for NullInjector {
        fn apply(&mut self, _event: &InputEvent, _target: MonitorRect) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn test_hub_with_control(max_clients: usize, control_available: bool) -> Arc<Hub> {
        Hub::with_injector(
            HubConfig {
                max_clients,
                initial_config: PipelineConfig {
                    max_width: 1920,
                    max_height: 720,
                    quality: 75,
                    max_fps: 60,
                },
                initial_target: CaptureTarget::Monitor(0),
                initial_monitors: vec![MonitorInfo {
                    id: 0,
                    name: "Primary".into(),
                    width: 1920,
                    height: 1080,
                    is_primary: true,
                    rect: Some(MonitorRect {
                        left: 0,
                        top: 0,
                        right: 1920,
                        bottom: 1080,
                    }),
                }],
                webrtc_enabled: true,
                audio_enabled: true,
                audio_config: AudioConfig::default(),
                candidate_ips: vec![Ipv4Addr::new(192, 168, 1, 42)],
                control_available,
            },
            Box::new(NullInjector),
        )
    }

    fn test_hub(max_clients: usize) -> Arc<Hub> {
        test_hub_with_control(max_clients, false)
    }

    #[test]
    fn control_gate_enforces_exclusive_controller_and_live_toggle() {
        let hub = test_hub_with_control(2, true);
        let ip1 = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 15));
        let ip2 = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 16));

        let g1 = hub.try_acquire_viewer(ip1, "iPhone".into()).unwrap();
        let g2 = hub.try_acquire_viewer(ip2, "Android".into()).unwrap();

        let click = InputEvent::MouseDown {
            button: MouseButton::Left,
            x: Some(0.5),
            y: Some(0.5),
        };

        // Clients start with local control OFF until toggled ON from the phone.
        assert_eq!(
            hub.dispatch_input(g1.id(), g1.is_control_active(), click.clone()),
            InputDispatchResult::Ignored
        );

        // g1 turns control ON -> claims exclusive controller lock; g2 rejected with BusyByOtherViewer.
        assert_eq!(g1.set_control(true), Ok(()));
        assert_eq!(
            g2.set_control(true),
            Err(ControlToggleError::BusyByOtherViewer)
        );
        assert!(!g2.is_control_active());
        assert_eq!(
            hub.dispatch_input(g1.id(), g1.is_control_active(), click.clone()),
            InputDispatchResult::Dispatched
        );
        assert_eq!(
            hub.dispatch_input(g2.id(), g2.is_control_active(), click.clone()),
            InputDispatchResult::Ignored
        );

        // Host lock via `c` hotkey blocks input with ReadOnly.
        assert_eq!(hub.toggle_control(), Some(false));
        assert_eq!(
            g2.set_control(true),
            Err(ControlToggleError::LockedByHost)
        );
        assert_eq!(
            hub.dispatch_input(g1.id(), g1.is_control_active(), click.clone()),
            InputDispatchResult::ReadOnly
        );
        assert_eq!(hub.toggle_control(), Some(true));

        // Dropping g1 frees the controller slot so g2 can enable control.
        drop(g1);
        assert_eq!(g2.set_control(true), Ok(()));
        assert_eq!(
            hub.dispatch_input(g2.id(), g2.is_control_active(), click.clone()),
            InputDispatchResult::Dispatched
        );

        // Pause blocks input.
        hub.toggle_pause();
        assert_eq!(
            hub.dispatch_input(g2.id(), g2.is_control_active(), click),
            InputDispatchResult::Ignored
        );
    }

    #[test]
    fn watch_channel_drops_stale_frames_for_slow_consumer() {
        let hub = test_hub(2);
        let mut rx = hub.subscribe_frames();

        for id in 1..=10u32 {
            let frame = Arc::new(EncodedFrame {
                frame_id: id,
                width: 1280,
                height: 720,
                wire_bytes: Bytes::from_static(&[0u8; 20]),
                payload_len: 6,
            });
            hub.publish_frame(frame, 30.0);
        }

        let latest = rx
            .borrow_and_update()
            .clone()
            .expect("latest frame present");
        assert_eq!(latest.frame_id, 10);
    }

    #[test]
    fn viewer_cap_and_transport_switch_accounted_cleanly() {
        let hub = test_hub(1);
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 15));

        assert!(!hub.desired_state().should_capture());

        let guard = hub
            .try_acquire_viewer(ip, "iPhone".into())
            .expect("first viewer allowed");
        assert!(hub.desired_state().should_capture());
        assert_eq!(hub.desired_state().h264_viewers, 1);
        assert_eq!(hub.desired_state().jpeg_viewers, 0);

        // Switch to JPEG fallback
        guard.set_transport(TransportMode::Jpeg);
        assert_eq!(hub.desired_state().h264_viewers, 0);
        assert_eq!(hub.desired_state().jpeg_viewers, 1);

        // Second viewer blocked while cap = 1.
        assert_eq!(hub.try_acquire_viewer(ip, "Android".into()).err(), Some(1));

        drop(guard);
        assert!(!hub.desired_state().should_capture());
        assert_eq!(hub.desired_state().h264_viewers, 0);
        assert_eq!(hub.desired_state().jpeg_viewers, 0);

        assert!(hub.try_acquire_viewer(ip, "Android".into()).is_ok());
    }

    #[test]
    fn audio_listener_lifecycle_suspends_on_mute_fallback_pause_and_drop() {
        let hub = test_hub(2);
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20));

        assert!(!hub.audio_desired_state().should_capture());

        let guard = hub.try_acquire_viewer(ip, "Android".into()).unwrap();
        // Viewers connect muted by default so WASAPI stays idle.
        assert!(!hub.audio_desired_state().should_capture());
        assert_eq!(hub.audio_desired_state().listeners, 0);

        assert_eq!(guard.set_audio(true), Ok(()));
        assert!(hub.audio_desired_state().should_capture());
        assert_eq!(hub.audio_desired_state().listeners, 1);

        // Explicit client mute decrements listeners immediately.
        assert_eq!(guard.set_audio(false), Ok(()));
        assert!(!hub.audio_desired_state().should_capture());
        assert_eq!(hub.audio_desired_state().listeners, 0);
        assert_eq!(guard.set_audio(true), Ok(()));
        assert_eq!(hub.audio_desired_state().listeners, 1);

        // Host mute suspends capture without losing listener count.
        assert_eq!(hub.toggle_audio_mute(), Some(true));
        assert!(!hub.audio_desired_state().should_capture());
        assert_eq!(hub.toggle_audio_mute(), Some(false));
        assert!(hub.audio_desired_state().should_capture());

        // Host pause suspends audio capture too.
        assert!(hub.toggle_pause());
        assert!(!hub.audio_desired_state().should_capture());
        assert!(!hub.toggle_pause());
        assert!(hub.audio_desired_state().should_capture());

        // Switching to JPEG clears viewer audio subscription and rejects SetAudio(true).
        guard.set_transport(TransportMode::Jpeg);
        assert!(!hub.audio_desired_state().should_capture());
        assert_eq!(hub.audio_desired_state().listeners, 0);
        assert!(guard.set_audio(true).is_err());

        // Re-enabling WebRTC + audio, then dropping guard releases cleanly.
        guard.set_transport(TransportMode::Webrtc);
        assert_eq!(guard.set_audio(true), Ok(()));
        assert_eq!(hub.audio_desired_state().listeners, 1);
        drop(guard);
        assert!(!hub.audio_desired_state().should_capture());
        assert_eq!(hub.audio_desired_state().listeners, 0);

        // Shutdown wakes audio waiters cleanly.
        let hub_wait = Arc::clone(&hub);
        let waiter = std::thread::spawn(move || hub_wait.wait_until_audio_active_or_shutdown());
        std::thread::sleep(Duration::from_millis(15));
        hub.trigger_shutdown();
        let st = waiter.join().expect("audio waiter woke on shutdown");
        assert!(st.shutdown);
        assert!(!st.should_capture());
    }
}
