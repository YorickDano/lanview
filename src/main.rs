mod audio;
mod capture;
mod cli;
mod encode;
mod input;
mod network;
mod protocol;
mod security;
mod server;

use std::io::IsTerminal;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use clap::Parser;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal;
use tokio::net::TcpListener;
use tracing::{info, warn};
use xxhash_rust::xxh3::xxh3_64;

use crate::audio::supervisor::spawn_audio_supervisor;
use crate::audio::{AudioConfig, default_audio_capturer};
use crate::capture::supervisor::spawn_capture_supervisor;
use crate::capture::{CaptureSessionConfig, CaptureTarget, default_capturer};
use crate::cli::{Cli, CodecMode};
#[cfg(windows)]
use crate::encode::h264_mf::{MfH264Encoder, target_bitrate_bps};
use crate::encode::jpeg::JpegEncoder;
use crate::encode::{BgraScaler, FramePipeline, PipelineConfig, ProcessOutcome};
use crate::network::{BannerConfig, discover_lan_ip, print_startup_banner};
use crate::protocol::BINARY_HEADER_LEN;
use crate::security::auth::AuthManager;
use crate::server::hub::{Hub, HubConfig};
use crate::server::{AppState, build_router};

#[tokio::main]
async fn main() -> Result<()> {
    input::init_dpi_awareness();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("lanview=warn")),
        )
        .init();

    let cli = Cli::parse();
    if cli.list_audio_devices {
        return list_audio_devices();
    }
    if cli.bench {
        return run_benchmark(&cli);
    }

    run_server(cli).await
}

fn list_audio_devices() -> Result<()> {
    let devices = default_audio_capturer().enumerate_devices()?;
    if devices.is_empty() {
        println!("No active Windows audio playback devices found.");
        return Ok(());
    }
    println!("Available playback audio devices ({}):", devices.len());
    for (idx, dev) in devices.iter().enumerate() {
        let marker = if dev.is_default { " [Default]" } else { "" };
        println!("  [{idx}] {}{marker}", dev.name);
    }
    Ok(())
}

async fn run_server(cli: Cli) -> Result<()> {
    let capturer = default_capturer();
    let monitors = capturer.enumerate_monitors().unwrap_or_else(|err| {
        warn!("initial monitor enumeration failed (will retry on connect): {err}");
        Vec::new()
    });

    let initial_target = match &cli.window {
        Some(title) => CaptureTarget::Window(title.clone()),
        None => {
            let idx = if monitors.is_empty() || cli.monitor < monitors.len() {
                cli.monitor
            } else {
                monitors.iter().position(|m| m.is_primary).unwrap_or(0)
            };
            CaptureTarget::Monitor(idx)
        }
    };

    let target_desc = match &initial_target {
        CaptureTarget::Window(title) => format!("Window matching \"{title}\""),
        CaptureTarget::Monitor(idx) => monitors
            .get(*idx)
            .map(|m| m.name.clone())
            .unwrap_or_else(|| format!("Monitor #{idx}")),
    };

    let webrtc_enabled = cli.codec != CodecMode::Jpeg;
    let audio_enabled = webrtc_enabled && !cli.no_audio;
    let audio_config = AudioConfig {
        bitrate_kbps: cli.audio_bitrate,
        device_filter: cli.audio_device.clone(),
    };
    let transport_desc = match cli.codec {
        CodecMode::Auto => "WebRTC H.264 (GPU/SW) + JPEG fallback".to_string(),
        CodecMode::H264 => "WebRTC H.264 (GPU/SW)".to_string(),
        CodecMode::Jpeg => "JPEG over WebSocket".to_string(),
    };
    let audio_base_desc = if !webrtc_enabled {
        "Disabled (requires WebRTC)".to_string()
    } else if cli.no_audio {
        "Disabled (--no-audio)".to_string()
    } else if let Some(ref dev) = cli.audio_device {
        format!("Opus {} kbps (device \"{}\")", cli.audio_bitrate, dev.trim())
    } else {
        format!("Opus {} kbps", cli.audio_bitrate)
    };

    let initial_config = PipelineConfig {
        max_width: cli.max_width,
        max_height: cli.max_height,
        quality: cli.quality,
        max_fps: cli.fps,
    };

    let (listener, bound_port) = bind_listener(cli.port, cli.strict_port).await?;
    let discovery = discover_lan_ip(cli.ip);

    let mut candidate_ips = vec![discovery.primary];
    for c in &discovery.candidates {
        if c.score >= 0 && !candidate_ips.contains(&c.ip) {
            candidate_ips.push(c.ip);
        }
    }

    let window_mode = matches!(initial_target, CaptureTarget::Window(_));
    let control_available = !cli.no_control && !window_mode;
    if !cli.no_control && window_mode {
        println!("[!] Remote control is disabled in --window mode (requires full monitor capture).");
    }
    if control_available && cli.no_cursor {
        println!("[!] Warning: --no-cursor is set while remote control is available; cursor will not be visible on phone.");
    }

    let auth = Arc::new(AuthManager::new());
    let hub = Hub::new(HubConfig {
        max_clients: usize::from(cli.max_clients),
        initial_config,
        initial_target,
        initial_monitors: monitors,
        webrtc_enabled,
        audio_enabled,
        audio_config,
        candidate_ips,
        control_available,
    });

    let banner_cfg = BannerConfig {
        discovery,
        port: bound_port,
        max_clients: cli.max_clients,
        target_desc,
        transport_desc,
        audio_base_desc,
        audio_enabled,
        control_available,
        window_mode,
    };

    let secrets = auth.current_secrets();
    print_startup_banner(
        &banner_cfg,
        &secrets.pin,
        &secrets.qr_token,
        hub.is_audio_muted(),
        hub.is_control_enabled(),
    );

    let capture_thread = spawn_capture_supervisor(capturer, Arc::clone(&hub), !cli.no_cursor);
    let audio_thread = if audio_enabled {
        Some(spawn_audio_supervisor(
            default_audio_capturer(),
            Arc::clone(&hub),
        ))
    } else {
        None
    };

    let hotkey_handle = spawn_host_hotkeys(Arc::clone(&hub), Arc::clone(&auth), banner_cfg);

    let hub_ctrlc = Arc::clone(&hub);
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            println!("\n[!] Shutting down...");
            hub_ctrlc.trigger_shutdown();
        }
    });

    let app = build_router(AppState {
        auth: Arc::clone(&auth),
        hub: Arc::clone(&hub),
        allow_non_private: cli.allow_non_private,
    });

    let mut shutdown_rx = hub.subscribe_shutdown();
    let shutdown_fut = async move {
        while !*shutdown_rx.borrow() {
            if shutdown_rx.changed().await.is_err() {
                break;
            }
        }
    };

    info!(port = bound_port, "HTTP/WebSocket server listening");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_fut)
    .await
    .context("HTTP server failed")?;

    hub.trigger_shutdown();
    if let Err(err) = capture_thread.join() {
        warn!("capture supervisor thread join error: {err:?}");
    }
    if let Some(h) = audio_thread
        && let Err(err) = h.join()
    {
        warn!("audio supervisor thread join error: {err:?}");
    }
    if let Some(h) = hotkey_handle {
        let _ = h.join();
    }

    println!("[*] lanview stopped cleanly.");
    Ok(())
}

async fn bind_listener(start_port: u16, strict_port: bool) -> Result<(TcpListener, u16)> {
    let max_tries: u16 = if strict_port { 1 } else { 20 };
    for offset in 0..max_tries {
        let Some(port) = start_port.checked_add(offset) else {
            break;
        };
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
        match TcpListener::bind(addr).await {
            Ok(listener) => {
                if offset > 0 {
                    println!("[!] Port {start_port} was in use; bound to port {port} instead.");
                }
                return Ok((listener, port));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse && !strict_port => {
                continue;
            }
            Err(err) => {
                return Err(anyhow!("failed to bind port {port}: {err}"));
            }
        }
    }
    Err(anyhow!(
        "no available TCP port found starting from {start_port}"
    ))
}

struct RawModeGuard;

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
    }
}

fn spawn_host_hotkeys(
    hub: Arc<Hub>,
    auth: Arc<AuthManager>,
    banner_cfg: BannerConfig,
) -> Option<std::thread::JoinHandle<()>> {
    if !std::io::stdin().is_terminal() {
        return None;
    }

    let handle = std::thread::Builder::new()
        .name("lanview-keys".to_string())
        .spawn(move || {
            if terminal::enable_raw_mode().is_err() {
                return;
            }
            let _guard = RawModeGuard;

            while !hub.is_shutdown() {
                let ready = match event::poll(Duration::from_millis(150)) {
                    Ok(r) => r,
                    Err(_) => break,
                };
                if !ready {
                    continue;
                }
                let Ok(Event::Key(key)) = event::read() else {
                    continue;
                };
                if key.kind != KeyEventKind::Press {
                    continue;
                }

                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
                {
                    let _ = terminal::disable_raw_mode();
                    println!("\n[!] Shutting down...");
                    hub.trigger_shutdown();
                    break;
                }

                match key.code {
                    KeyCode::Char('c') | KeyCode::Char('C') => {
                        let _ = terminal::disable_raw_mode();
                        match hub.toggle_control() {
                            Some(true) => {
                                println!("[!] Remote control UNLOCKED (toggleable on phone, press 'c' to lock)");
                            }
                            Some(false) => {
                                println!("[!] Remote control LOCKED by host (press 'c' to unlock)");
                            }
                            None => {
                                println!("[!] Remote control disabled for this session");
                            }
                        }
                        let _ = terminal::enable_raw_mode();
                    }
                    KeyCode::Char('a') | KeyCode::Char('A') => {
                        let _ = terminal::disable_raw_mode();
                        match hub.toggle_audio_mute() {
                            Some(true) => {
                                println!("[!] Host audio MUTED (press 'a' to unmute)");
                            }
                            Some(false) => {
                                println!("[!] Host audio UNMUTED");
                            }
                            None => {
                                println!("[!] Audio is disabled for this session");
                            }
                        }
                        let _ = terminal::enable_raw_mode();
                    }
                    KeyCode::Char('p') | KeyCode::Char('P') => {
                        let paused = hub.toggle_pause();
                        let _ = terminal::disable_raw_mode();
                        if paused {
                            println!("[!] Stream PAUSED (press 'p' to resume)");
                        } else {
                            println!("[!] Stream RESUMED");
                        }
                        let _ = terminal::enable_raw_mode();
                    }
                    KeyCode::Char('k') | KeyCode::Char('K') => {
                        hub.kick_all();
                        let secrets = auth.rotate_all();
                        let _ = terminal::disable_raw_mode();
                        println!("[!] Kicked all viewers and rotated PIN + QR token.");
                        print_startup_banner(
                            &banner_cfg,
                            &secrets.pin,
                            &secrets.qr_token,
                            hub.is_audio_muted(),
                            hub.is_control_enabled(),
                        );
                        let _ = terminal::enable_raw_mode();
                    }
                    KeyCode::Char('q') | KeyCode::Char('Q') => {
                        let _ = terminal::disable_raw_mode();
                        println!("[!] Shutting down...");
                        hub.trigger_shutdown();
                        break;
                    }
                    _ => {}
                }
            }
        })
        .ok()?;

    Some(handle)
}

// --- Local Pipeline Benchmark (--bench) ---

struct BenchStats {
    arrived: u64,
    encoded: u64,
    keyframes: u64,
    skipped_static: u64,
    total_copy_us: u64,
    total_hash_us: u64,
    total_resize_us: u64,
    total_encode_us: u64,
    total_pipeline_us: u64,
    total_bytes: u64,
    sample_written: bool,
    backend_label: String,
    src_dims: (u32, u32),
    dst_dims: (u32, u32),
    done: bool,
}

fn run_benchmark(cli: &Cli) -> Result<()> {
    let capturer = default_capturer();
    let monitors = capturer.enumerate_monitors()?;
    println!("Detected monitors ({}):", monitors.len());
    for m in &monitors {
        println!("  [{}] {}", m.id, m.name);
    }

    let target = match &cli.window {
        Some(title) => CaptureTarget::Window(title.clone()),
        None => CaptureTarget::Monitor(cli.monitor),
    };

    let pipeline_cfg = PipelineConfig {
        max_width: cli.max_width,
        max_height: cli.max_height,
        quality: cli.quality,
        max_fps: cli.fps,
    };

    let bench_h264 = cli.codec != CodecMode::Jpeg;

    let stats = Arc::new((
        Mutex::new(BenchStats {
            arrived: 0,
            encoded: 0,
            keyframes: 0,
            skipped_static: 0,
            total_copy_us: 0,
            total_hash_us: 0,
            total_resize_us: 0,
            total_encode_us: 0,
            total_pipeline_us: 0,
            total_bytes: 0,
            sample_written: false,
            backend_label: if bench_h264 {
                "H.264 Media Foundation".to_string()
            } else {
                "JPEG SIMD".to_string()
            },
            src_dims: (0, 0),
            dst_dims: (0, 0),
            done: false,
        }),
        Condvar::new(),
    ));

    let stop_flag = Arc::new(AtomicBool::new(false));
    let target_frames = cli.bench_frames;
    let bench_out = cli.bench_out.clone();

    let stats_cb = Arc::clone(&stats);
    let stop_cb = Arc::clone(&stop_flag);
    let start_time = Instant::now();

    let mut jpeg_pipeline = FramePipeline::new(JpegEncoder::new());
    let mut scaler = BgraScaler::new();
    #[cfg(windows)]
    let mut h264_enc: Option<MfH264Encoder> = None;
    #[cfg(windows)]
    let mut h264_out: Vec<u8> = Vec::with_capacity(128 * 1024);

    let handle = capturer.start_capture(
        CaptureSessionConfig {
            target,
            with_cursor: !cli.no_cursor,
            min_update_interval_ms: None,
        },
        Arc::clone(&stop_flag),
        None,
        Box::new(move |frame| {
            let mut st = stats_cb.0.lock().unwrap();
            if st.done {
                return;
            }
            st.arrived += 1;
            st.total_copy_us += frame.copy_us;
            st.src_dims = (frame.width, frame.height);

            if bench_h264 {
                #[cfg(windows)]
                {
                    let t0 = Instant::now();
                    let _ = xxh3_64(frame.bgra);
                    let hash_us = t0.elapsed().as_micros() as u64;

                    let t_r = Instant::now();
                    let (dst_w, dst_h, scaled) = match scaler.scale_if_needed(
                        frame.bgra,
                        frame.width,
                        frame.height,
                        pipeline_cfg.max_width,
                        pipeline_cfg.max_height,
                    ) {
                        Ok(v) => v,
                        Err(err) => {
                            eprintln!("Resize error: {err}");
                            return;
                        }
                    };
                    let resize_us = t_r.elapsed().as_micros() as u64;

                    let bitrate =
                        target_bitrate_bps(dst_w, dst_h, pipeline_cfg.quality, pipeline_cfg.max_fps);
                    if h264_enc.is_none() {
                        match MfH264Encoder::new(dst_w, dst_h, pipeline_cfg.max_fps, bitrate) {
                            Ok(enc) => {
                                st.backend_label =
                                    format!("{} ({:?})", enc.backend_name(), enc.backend_kind());
                                h264_enc = Some(enc);
                            }
                            Err(err) => {
                                eprintln!("H.264 init failed: {err}");
                                st.done = true;
                                stop_cb.store(true, Ordering::SeqCst);
                                stats_cb.1.notify_all();
                                return;
                            }
                        }
                    }

                    let t_e = Instant::now();
                    if let Some(enc) = h264_enc.as_mut() {
                        let force_kf = st.arrived == 1;
                        match enc.encode_bgra(scaled, force_kf, &mut h264_out) {
                            Ok(Some(unit)) => {
                                let encode_us = t_e.elapsed().as_micros() as u64;
                                st.encoded += 1;
                                if unit.is_keyframe {
                                    st.keyframes += 1;
                                }
                                st.dst_dims = (dst_w, dst_h);
                                st.total_hash_us += hash_us;
                                st.total_resize_us += resize_us;
                                st.total_encode_us += encode_us;
                                st.total_pipeline_us += hash_us + resize_us + encode_us;
                                st.total_bytes += unit.len as u64;
                            }
                            Ok(None) => {}
                            Err(err) => eprintln!("H.264 encode error: {err}"),
                        }
                    }
                }
            } else {
                let force = !st.sample_written;
                match jpeg_pipeline.process_bgra(
                    frame.bgra,
                    frame.width,
                    frame.height,
                    frame.timestamp_ms,
                    pipeline_cfg,
                    force,
                ) {
                    Ok(ProcessOutcome::Encoded { frame: enc, timings }) => {
                        st.encoded += 1;
                        st.dst_dims = (enc.width, enc.height);
                        st.total_hash_us += timings.hash_us;
                        st.total_resize_us += timings.resize_us;
                        st.total_encode_us += timings.encode_us;
                        st.total_pipeline_us += timings.total_us();
                        st.total_bytes += enc.payload_len as u64;
                        if !st.sample_written {
                            if let Err(err) =
                                std::fs::write(&bench_out, &enc.wire_bytes[BINARY_HEADER_LEN..])
                            {
                                eprintln!(
                                    "Failed to write sample JPEG {}: {err}",
                                    bench_out.display()
                                );
                            } else {
                                st.sample_written = true;
                            }
                        }
                    }
                    Ok(ProcessOutcome::SkippedStatic { hash_us }) => {
                        st.skipped_static += 1;
                        st.total_hash_us += hash_us;
                    }
                    Err(err) => {
                        eprintln!("Pipeline error: {err}");
                    }
                }
            }

            if st.arrived >= target_frames {
                st.done = true;
                stop_cb.store(true, Ordering::SeqCst);
                stats_cb.1.notify_all();
            }
        }),
        {
            let stats_closed = Arc::clone(&stats);
            Box::new(move || {
                let mut st = stats_closed.0.lock().unwrap();
                st.done = true;
                stats_closed.1.notify_all();
            })
        },
    )?;

    let timeout = Duration::from_secs(15);
    let (lock, cvar) = &*stats;
    let mut guard = lock.lock().unwrap();
    while !guard.done {
        let elapsed = start_time.elapsed();
        if elapsed >= timeout {
            guard.done = true;
            break;
        }
        let (new_guard, wait_res) = cvar.wait_timeout(guard, timeout - elapsed).unwrap();
        guard = new_guard;
        if wait_res.timed_out() {
            guard.done = true;
            break;
        }
    }
    let summary = BenchStats {
        arrived: guard.arrived,
        encoded: guard.encoded,
        keyframes: guard.keyframes,
        skipped_static: guard.skipped_static,
        total_copy_us: guard.total_copy_us,
        total_hash_us: guard.total_hash_us,
        total_resize_us: guard.total_resize_us,
        total_encode_us: guard.total_encode_us,
        total_pipeline_us: guard.total_pipeline_us,
        total_bytes: guard.total_bytes,
        sample_written: guard.sample_written,
        backend_label: guard.backend_label.clone(),
        src_dims: guard.src_dims,
        dst_dims: guard.dst_dims,
        done: guard.done,
    };
    drop(guard);

    let _ = handle.stop();
    let elapsed_s = start_time.elapsed().as_secs_f64();

    println!("\n=== lanview Benchmark Summary ===");
    println!("Encoder:    {}", summary.backend_label);
    println!("Elapsed:    {:.2}s", elapsed_s);
    println!(
        "Resolution: {}x{} -> {}x{}",
        summary.src_dims.0, summary.src_dims.1, summary.dst_dims.0, summary.dst_dims.1
    );
    println!(
        "Frames:     arrived={}, encoded={}, keyframes={}, skipped_static={}",
        summary.arrived, summary.encoded, summary.keyframes, summary.skipped_static
    );
    if summary.encoded > 0 {
        let enc = summary.encoded as f64;
        let avg_copy = (summary.total_copy_us as f64) / (summary.arrived.max(1) as f64) / 1000.0;
        let avg_hash = (summary.total_hash_us as f64) / (summary.arrived.max(1) as f64) / 1000.0;
        let avg_resize = (summary.total_resize_us as f64) / enc / 1000.0;
        let avg_encode = (summary.total_encode_us as f64) / enc / 1000.0;
        let avg_total = (summary.total_pipeline_us as f64) / enc / 1000.0;
        let avg_kb = (summary.total_bytes as f64) / enc / 1024.0;
        println!(
            "Avg time:   copy={avg_copy:.2}ms, hash={avg_hash:.2}ms, resize={avg_resize:.2}ms, encode={avg_encode:.2}ms, total={avg_total:.2}ms"
        );
        println!("Avg frame:  {avg_kb:.1} KB (quality={})", cli.quality);
    }
    if summary.sample_written {
        println!("Sample JPEG written to: {}", cli.bench_out.display());
    }

    Ok(())
}
