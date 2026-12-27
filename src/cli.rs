use std::net::Ipv4Addr;
use std::path::PathBuf;

use clap::{Parser, ValueEnum};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CodecMode {
    /// WebRTC H.264 (GPU/SW Media Foundation) with automatic JPEG fallback
    Auto,
    /// Force H.264 WebRTC streaming (and H.264 benchmark in --bench mode)
    H264,
    /// Force JPEG-over-WebSocket streaming only (disables WebRTC)
    Jpeg,
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "lanview",
    version,
    about = "Single-binary LAN screen streaming server for mobile browsers"
)]
pub struct Cli {
    /// HTTP/WebSocket listen port (auto-increments if busy unless --strict-port is set)
    #[arg(long, default_value_t = 8787)]
    pub port: u16,

    /// Fail instead of trying subsequent ports when --port is already in use
    #[arg(long)]
    pub strict_port: bool,

    /// Override advertised LAN IPv4 address (skips automatic adapter selection)
    #[arg(long)]
    pub ip: Option<Ipv4Addr>,

    /// Video transport/codec mode: auto (WebRTC H.264 + JPEG fallback), h264, or jpeg
    #[arg(long, value_enum, default_value_t = CodecMode::Auto)]
    pub codec: CodecMode,

    /// Target maximum frame rate (1..=60)
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..=60))]
    pub fps: u32,

    /// Initial quality level (10..=95; maps to JPEG quality and H.264 bitrate)
    #[arg(long, default_value_t = 75, value_parser = clap::value_parser!(u8).range(10..=95))]
    pub quality: u8,

    /// Maximum output frame height in pixels (240..=2160)
    #[arg(long, default_value_t = 720, value_parser = clap::value_parser!(u32).range(240..=2160))]
    pub max_height: u32,

    /// Maximum output frame width in pixels (320..=3840)
    #[arg(long, default_value_t = 1920, value_parser = clap::value_parser!(u32).range(320..=3840))]
    pub max_width: u32,

    /// Maximum simultaneous connected viewers
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=32))]
    pub max_clients: u16,

    /// Initial 0-based monitor index to capture
    #[arg(long, default_value_t = 0)]
    pub monitor: usize,

    /// Capture a single window whose title contains this substring (case-insensitive)
    #[arg(long)]
    pub window: Option<String>,

    /// Hide mouse cursor from the captured stream
    #[arg(long)]
    pub no_cursor: bool,

    /// Enable remote mouse and keyboard control from connected mobile browsers (disabled by default)
    #[arg(long)]
    pub control: bool,

    /// Allow HTTP/WS requests from non-RFC1918 source IP addresses
    #[arg(long)]
    pub allow_non_private: bool,

    /// Run local capture + resize + encode benchmark and exit
    #[arg(long)]
    pub bench: bool,

    /// Number of frames to capture in --bench mode
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u64).range(1..=10000))]
    pub bench_frames: u64,

    /// Output path for the sample JPEG written in --bench mode (when benchmarking JPEG)
    #[arg(long, default_value = "lanview_bench.jpg")]
    pub bench_out: PathBuf,
}
