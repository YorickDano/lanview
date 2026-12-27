use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const PROTOCOL_VERSION: u8 = 1;
pub const BINARY_HEADER_LEN: usize = 14;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Codec {
    Jpeg = 1,
    WebP = 2,
    H264 = 3,
}

impl TryFrom<u8> for Codec {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Jpeg),
            2 => Ok(Self::WebP),
            3 => Ok(Self::H264),
            other => Err(ProtocolError::UnknownCodec(other)),
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub enum ProtocolError {
    #[error("binary frame too short: expected at least {BINARY_HEADER_LEN} bytes, got {0}")]
    FrameTooShort(usize),
    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u8),
    #[error("unknown codec id: {0}")]
    UnknownCodec(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BinaryFrameHeader {
    pub version: u8,
    pub codec: Codec,
    pub frame_id: u32,
    pub timestamp_ms: u64,
}

impl BinaryFrameHeader {
    pub fn new(codec: Codec, frame_id: u32, timestamp_ms: u64) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            codec,
            frame_id,
            timestamp_ms,
        }
    }

    pub fn encode_into(&self, dst: &mut [u8; BINARY_HEADER_LEN]) {
        dst[0] = self.version;
        dst[1] = self.codec as u8;
        dst[2..6].copy_from_slice(&self.frame_id.to_be_bytes());
        dst[6..14].copy_from_slice(&self.timestamp_ms.to_be_bytes());
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn decode(bytes: &[u8]) -> Result<(Self, &[u8]), ProtocolError> {
        if bytes.len() < BINARY_HEADER_LEN {
            return Err(ProtocolError::FrameTooShort(bytes.len()));
        }
        let version = bytes[0];
        if version != PROTOCOL_VERSION {
            return Err(ProtocolError::UnsupportedVersion(version));
        }
        let codec = Codec::try_from(bytes[1])?;
        let frame_id = u32::from_be_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
        let timestamp_ms = u64::from_be_bytes([
            bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13],
        ]);
        Ok((
            Self {
                version,
                codec,
                frame_id,
                timestamp_ms,
            },
            &bytes[BINARY_HEADER_LEN..],
        ))
    }
}

/// Encodes a complete wire binary media frame (14-byte big-endian header + payload)
/// into a reusable buffer without extra intermediate allocations.
pub fn write_binary_frame(header: &BinaryFrameHeader, payload: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(BINARY_HEADER_LEN + payload.len());
    let mut hdr = [0u8; BINARY_HEADER_LEN];
    header.encode_into(&mut hdr);
    out.extend_from_slice(&hdr);
    out.extend_from_slice(payload);
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct MonitorRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl MonitorRect {
    pub fn width(&self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub fn height(&self) -> i32 {
        (self.bottom - self.top).max(0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MonitorInfo {
    pub id: usize,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rect: Option<MonitorRect>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StreamMode {
    ViewOnly,
    Control,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TransportMode {
    Webrtc,
    Jpeg,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostState {
    Active,
    Paused,
    Locked,
    Reconnecting,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    ReadOnlyMode,
    InvalidConfig,
    Kicked,
    WebrtcFailed,
    InputBlocked,
    AudioUnavailable,
    ControlBusy,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    StreamMeta {
        protocol_version: u8,
        mode: StreamMode,
        control_available: bool,
        webrtc_enabled: bool,
        audio_enabled: bool,
        audio_muted: bool,
        active_monitor_id: usize,
        width: u32,
        height: u32,
        monitors: Vec<MonitorInfo>,
    },
    HostStatus {
        state: HostState,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    WebrtcAnswer {
        sdp: String,
    },
    Pong {
        client_ts: u64,
        server_fps: f32,
        quality: u8,
    },
    Error {
        code: ErrorCode,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum RemoteKey {
    Enter,
    Backspace,
    Tab,
    Escape,
    Delete,
    Space,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Home,
    End,
    PageUp,
    PageDown,
    Control,
    Alt,
    Shift,
    Meta,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputEvent {
    MouseMove {
        x: f32,
        y: f32,
    },
    MouseMoveRel {
        dx: i32,
        dy: i32,
    },
    MouseDown {
        button: MouseButton,
        #[serde(default)]
        x: Option<f32>,
        #[serde(default)]
        y: Option<f32>,
    },
    MouseUp {
        button: MouseButton,
        #[serde(default)]
        x: Option<f32>,
        #[serde(default)]
        y: Option<f32>,
    },
    MouseClick {
        button: MouseButton,
        #[serde(default)]
        x: Option<f32>,
        #[serde(default)]
        y: Option<f32>,
        #[serde(default)]
        modifiers: Vec<RemoteKey>,
    },
    MouseWheel {
        dx: i32,
        dy: i32,
        #[serde(default)]
        x: Option<f32>,
        #[serde(default)]
        y: Option<f32>,
    },
    KeyDown {
        code: RemoteKey,
    },
    KeyUp {
        code: RemoteKey,
    },
    KeyCombo {
        keys: Vec<RemoteKey>,
    },
    Text {
        value: String,
    },
    ReleaseAll,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Ack {
        frame_id: u32,
    },
    SetConfig {
        #[serde(default)]
        max_height: Option<u32>,
        #[serde(default)]
        max_fps: Option<u32>,
        #[serde(default)]
        quality: Option<u8>,
        #[serde(default)]
        monitor_id: Option<usize>,
    },
    WebrtcOffer {
        sdp: String,
    },
    SetTransport {
        mode: TransportMode,
        #[serde(default)]
        reason: Option<String>,
    },
    SetAudio {
        enabled: bool,
    },
    SetControl {
        enabled: bool,
    },
    Ping {
        client_ts: u64,
    },
    InputEvent {
        payload: InputEvent,
    },
}

/// Evaluates whether a client message is rejected by the current stream mode.
#[cfg_attr(not(test), allow(dead_code))]
pub fn reject_if_read_only(msg: &ClientMessage, mode: StreamMode) -> Option<ServerMessage> {
    if mode == StreamMode::Control {
        return None;
    }
    match msg {
        ClientMessage::InputEvent { .. } => Some(ServerMessage::Error {
            code: ErrorCode::ReadOnlyMode,
            message: "Remote input is disabled in view-only mode".to_string(),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_frame_roundtrip() {
        let header = BinaryFrameHeader::new(Codec::Jpeg, 4210, 1_735_210_000_123);
        let payload = [0xFFu8, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        let mut wire = Vec::new();
        write_binary_frame(&header, &payload, &mut wire);

        assert_eq!(wire.len(), BINARY_HEADER_LEN + payload.len());
        let (decoded, decoded_payload) = BinaryFrameHeader::decode(&wire).expect("valid frame");
        assert_eq!(decoded, header);
        assert_eq!(decoded_payload, payload);
    }

    #[test]
    fn binary_frame_rejects_short_and_bad_version() {
        assert_eq!(
            BinaryFrameHeader::decode(&[1, 1, 0]),
            Err(ProtocolError::FrameTooShort(3))
        );
        let mut bad_ver = [0u8; BINARY_HEADER_LEN];
        bad_ver[0] = 99;
        bad_ver[1] = 1;
        assert_eq!(
            BinaryFrameHeader::decode(&bad_ver),
            Err(ProtocolError::UnsupportedVersion(99))
        );
    }

    #[test]
    fn client_messages_parse_and_input_event_rejected() {
        let ack: ClientMessage =
            serde_json::from_str(r#"{"type":"ack","frame_id":4210}"#).expect("ack");
        assert_eq!(ack, ClientMessage::Ack { frame_id: 4210 });
        assert!(reject_if_read_only(&ack, StreamMode::ViewOnly).is_none());

        let offer: ClientMessage =
            serde_json::from_str(r#"{"type":"webrtc_offer","sdp":"v=0\r\n"}"#).expect("offer");
        assert_eq!(
            offer,
            ClientMessage::WebrtcOffer {
                sdp: "v=0\r\n".into()
            }
        );

        let transport: ClientMessage =
            serde_json::from_str(r#"{"type":"set_transport","mode":"webrtc"}"#).expect("transport");
        assert_eq!(
            transport,
            ClientMessage::SetTransport {
                mode: TransportMode::Webrtc,
                reason: None,
            }
        );

        let audio: ClientMessage =
            serde_json::from_str(r#"{"type":"set_audio","enabled":true}"#).expect("set_audio");
        assert_eq!(audio, ClientMessage::SetAudio { enabled: true });
        assert!(reject_if_read_only(&audio, StreamMode::ViewOnly).is_none());

        let ctrl: ClientMessage =
            serde_json::from_str(r#"{"type":"set_control","enabled":true}"#).expect("set_control");
        assert_eq!(ctrl, ClientMessage::SetControl { enabled: true });
        assert!(reject_if_read_only(&ctrl, StreamMode::ViewOnly).is_none());

        let input: ClientMessage = serde_json::from_str(
            r#"{"type":"input_event","payload":{"kind":"mouse_down","button":"left","x":0.5,"y":0.25}}"#,
        )
        .expect("input_event");
        let err =
            reject_if_read_only(&input, StreamMode::ViewOnly).expect("must reject in view_only");
        assert!(matches!(
            err,
            ServerMessage::Error {
                code: ErrorCode::ReadOnlyMode,
                ..
            }
        ));
        assert!(reject_if_read_only(&input, StreamMode::Control).is_none());

        let text: ClientMessage = serde_json::from_str(
            r#"{"type":"input_event","payload":{"kind":"text","value":"Привет"}}"#,
        )
        .expect("unicode text input");
        assert_eq!(
            text,
            ClientMessage::InputEvent {
                payload: InputEvent::Text {
                    value: "Привет".into()
                }
            }
        );

        let combo: ClientMessage = serde_json::from_str(
            r#"{"type":"input_event","payload":{"kind":"key_combo","keys":["control","shift","escape"]}}"#,
        )
        .expect("atomic key_combo");
        assert_eq!(
            combo,
            ClientMessage::InputEvent {
                payload: InputEvent::KeyCombo {
                    keys: vec![RemoteKey::Control, RemoteKey::Shift, RemoteKey::Escape]
                }
            }
        );

        let click: ClientMessage = serde_json::from_str(
            r#"{"type":"input_event","payload":{"kind":"mouse_click","button":"left","x":0.5,"y":0.5,"modifiers":["control"]}}"#,
        )
        .expect("atomic mouse_click");
        assert_eq!(
            click,
            ClientMessage::InputEvent {
                payload: InputEvent::MouseClick {
                    button: MouseButton::Left,
                    x: Some(0.5),
                    y: Some(0.5),
                    modifiers: vec![RemoteKey::Control],
                }
            }
        );
    }

    #[test]
    fn server_messages_serialize_expected_shape() {
        let meta = ServerMessage::StreamMeta {
            protocol_version: PROTOCOL_VERSION,
            mode: StreamMode::ViewOnly,
            control_available: true,
            webrtc_enabled: true,
            audio_enabled: true,
            audio_muted: false,
            active_monitor_id: 0,
            width: 1280,
            height: 720,
            monitors: vec![MonitorInfo {
                id: 0,
                name: "Primary (2560x1440)".into(),
                width: 2560,
                height: 1440,
                is_primary: true,
                rect: None,
            }],
        };
        let json: serde_json::Value = serde_json::to_value(&meta).expect("serialize");
        assert_eq!(json["type"], "stream_meta");
        assert_eq!(json["mode"], "view_only");
        assert_eq!(json["control_available"], true);
        assert_eq!(json["webrtc_enabled"], true);
        assert_eq!(json["audio_enabled"], true);
        assert_eq!(json["audio_muted"], false);
        assert_eq!(json["monitors"][0]["is_primary"], true);

        let audio_err = ServerMessage::Error {
            code: ErrorCode::AudioUnavailable,
            message: "No playback device".into(),
        };
        let err_str = serde_json::to_string(&audio_err).expect("serialize audio_unavailable");
        assert!(err_str.contains(r#""code":"audio_unavailable""#));
        let roundtrip: ServerMessage =
            serde_json::from_str(&err_str).expect("deserialize audio_unavailable");
        assert_eq!(roundtrip, audio_err);

        let busy_err = ServerMessage::Error {
            code: ErrorCode::ControlBusy,
            message: "Busy".into(),
        };
        let busy_str = serde_json::to_string(&busy_err).expect("serialize control_busy");
        assert!(busy_str.contains(r#""code":"control_busy""#));
        let busy_rt: ServerMessage =
            serde_json::from_str(&busy_str).expect("deserialize control_busy");
        assert_eq!(busy_rt, busy_err);
    }
}
