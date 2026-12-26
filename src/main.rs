mod capture;
mod cli;
mod encode;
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

use crate::capture::supervisor::spawn_capture_supervisor;
use crate::capture::{CaptureSessionConfig, CaptureTarget, default_capturer};
use crate::cli::Cli;
use crate::encode::jpeg::JpegEncoder;
use crate::encode::{FramePipeline, PipelineConfig, ProcessOutcome};
use crate::network::{LanDiscovery, discover_lan_ip, print_startup_banner};
use crate::protocol::BINARY_HEADER_LEN;
use crate::security::auth::AuthManager;
use crate::server::hub::Hub;
use crate::server::{AppState, build_router};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("lanview=warn")),
        )
        .init();

    let cli = Cli::parse();
    if cli.bench {
        return run_benchmark(&cli);
    }

    run_server(cli).await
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

    let initial_config = PipelineConfig {
        max_width: cli.max_width,
        max_height: cli.max_height,
        quality: cli.quality,
        max_fps: cli.fps,
    };

    let (listener, bound_port) = bind_listener(cli.port, cli.strict_port).await?;
    let discovery = discover_lan_ip(cli.ip);

    let auth = Arc::new(AuthManager::new());
    let hub = Hub::new(
        usize::from(cli.max_clients),
        initial_config,
        initial_target,
        monitors,
    );

    let secrets = auth.current_secrets();
    print_startup_banner(
        &discovery,
        bound_port,
        &secrets.pin,
        &secrets.qr_token,
        cli.max_clients,
        &target_desc,
    );

    let capture_thread = spawn_capture_supervisor(capturer, Arc::clone(&hub), !cli.no_cursor);

    let hotkey_handle = spawn_host_hotkeys(
        Arc::clone(&hub),
        Arc::clone(&auth),
        discovery.clone(),
        bound_port,
        cli.max_clients,
        target_desc,
    );

    // Bridge OS Ctrl+C signal into Hub shutdown as well.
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

    // Ensure shutdown is broadcast and join background OS threads cleanly.
    hub.trigger_shutdown();
    if let Err(err) = capture_thread.join() {
        warn!("capture supervisor thread join error: {err:?}");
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
                    println!(
                        "[!] Port {start_port} was in use; bound to port {port} instead."
                    );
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
    discovery: LanDiscovery,
    port: u16,
    max_clients: u16,
    target_desc: String,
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

                // Handle Ctrl+C in raw mode explicitly.
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
                {
                    let _ = terminal::disable_raw_mode();
                    println!("\n[!] Shutting down...");
                    hub.trigger_shutdown();
                    break;
                }

                match key.code {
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
                            &discovery,
                            port,
                            &secrets.pin,
                            &secrets.qr_token,
                            max_clients,
                            &target_desc,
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

// --- Phase 1 Local Pipeline Benchmark (--bench) ---

struct BenchStats {
    arrived: u64,
    encoded: u64,
    skipped_static: u64,
    total_hash_us: u64,
    total_resize_us: u64,
    total_encode_us: u64,
    total_pipeline_us: u64,
    total_bytes: u64,
    sample_written: bool,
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

    let stats = Arc::new((
        Mutex::new(BenchStats {
            arrived: 0,
            encoded: 0,
            skipped_static: 0,
            total_hash_us: 0,
            total_resize_us: 0,
            total_encode_us: 0,
            total_pipeline_us: 0,
            total_bytes: 0,
            sample_written: false,
            src_dims: (0, 0),
            dst_dims: (0, 0),
            done: false,
        }),
        Condvar::new(),
    ));

    let stop_flag = Arc::new(AtomicBool::new(false));
    let mut pipeline = FramePipeline::new(JpegEncoder::new());
    let target_frames = cli.bench_frames;
    let bench_out = cli.bench_out.clone();

    let stats_cb = Arc::clone(&stats);
    let stop_cb = Arc::clone(&stop_flag);
    let start_time = Instant::now();

    let handle = capturer.start_capture(
        CaptureSessionConfig {
            target,
            with_cursor: !cli.no_cursor,
            min_update_interval_ms: None,
        },
        Arc::clone(&stop_flag),
        Box::new(move |frame| {
            let mut st = stats_cb.0.lock().unwrap();
            if st.done {
                return;
            }
            st.arrived += 1;
            st.src_dims = (frame.width, frame.height);

            let force = !st.sample_written;
            match pipeline.process_bgra(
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
                            eprintln!("Failed to write sample JPEG {}: {err}", bench_out.display());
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
        skipped_static: guard.skipped_static,
        total_hash_us: guard.total_hash_us,
        total_resize_us: guard.total_resize_us,
        total_encode_us: guard.total_encode_us,
        total_pipeline_us: guard.total_pipeline_us,
        total_bytes: guard.total_bytes,
        sample_written: guard.sample_written,
        src_dims: guard.src_dims,
        dst_dims: guard.dst_dims,
        done: guard.done,
    };
    drop(guard);

    let _ = handle.stop();
    let elapsed_s = start_time.elapsed().as_secs_f64();

    println!("\n=== lanview Benchmark Summary ===");
    println!("Elapsed: {:.2}s", elapsed_s);
    println!(
        "Resolution: {}x{} -> {}x{}",
        summary.src_dims.0, summary.src_dims.1, summary.dst_dims.0, summary.dst_dims.1
    );
    println!(
        "Frames: arrived={}, encoded={}, skipped_static={}",
        summary.arrived, summary.encoded, summary.skipped_static
    );
    if summary.encoded > 0 {
        let enc = summary.encoded as f64;
        let avg_hash = (summary.total_hash_us as f64) / (summary.arrived.max(1) as f64) / 1000.0;
        let avg_resize = (summary.total_resize_us as f64) / enc / 1000.0;
        let avg_encode = (summary.total_encode_us as f64) / enc / 1000.0;
        let avg_total = (summary.total_pipeline_us as f64) / enc / 1000.0;
        let avg_kb = (summary.total_bytes as f64) / enc / 1024.0;
        println!(
            "Avg pipeline: hash={avg_hash:.2}ms, resize={avg_resize:.2}ms, encode={avg_encode:.2}ms, total={avg_total:.2}ms"
        );
        println!("Avg JPEG size: {avg_kb:.1} KB (quality={})", cli.quality);
    }
    if summary.sample_written {
        println!("Sample JPEG written to: {}", cli.bench_out.display());
    }

    Ok(())
}
