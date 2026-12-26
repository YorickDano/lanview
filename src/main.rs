mod capture;
mod cli;
mod encode;
mod protocol;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Parser;

use crate::capture::{CaptureSessionConfig, CaptureTarget, default_capturer};
use crate::cli::Cli;
use crate::encode::jpeg::JpegEncoder;
use crate::encode::{FramePipeline, PipelineConfig, ProcessOutcome};
use crate::protocol::BINARY_HEADER_LEN;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("lanview=info")),
        )
        .init();

    let cli = Cli::parse();
    if cli.bench {
        return run_benchmark(&cli);
    }

    println!("lanview Phase 1 ready. Run with --bench to benchmark local capture + encode.");
    Ok(())
}

struct BenchStats {
    arrived: u64,
    encoded: u64,
    skipped_static: u64,
    total_hash_us: u64,
    total_resize_us: u64,
    total_encode_us: u64,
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

            // Force encode every frame during benchmark? No: measure real static-skip AND
            // force encode the first frame so a sample JPEG is always written.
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

    // Wait up to 15 seconds (a completely static desktop may emit fewer frames).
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
        let avg_kb = (summary.total_bytes as f64) / enc / 1024.0;
        println!(
            "Avg pipeline: hash={avg_hash:.2}ms, resize={avg_resize:.2}ms, encode={avg_encode:.2}ms, total={:.2}ms",
            avg_hash + avg_resize + avg_encode
        );
        println!("Avg JPEG size: {avg_kb:.1} KB (quality={})", cli.quality);
    }
    if summary.sample_written {
        println!("Sample JPEG written to: {}", cli.bench_out.display());
    }

    Ok(())
}
