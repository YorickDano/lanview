#[cfg(windows)]
pub mod h264_mf;
pub mod jpeg;

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::body::Bytes;
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use xxhash_rust::xxh3::xxh3_64;

use crate::protocol::{BinaryFrameHeader, Codec, write_binary_frame};

/// Trait seam for video/frame encoders (MVP: pure-Rust SIMD JPEG; GPU: Media Foundation H.264).
pub trait VideoEncoder: Send {
    fn codec(&self) -> Codec;

    /// Encodes tightly-packed BGRA8 pixels (`width * height * 4` bytes) into `out`.
    /// Implementations should reuse `out`'s allocation (clearing it before writing).
    fn encode_bgra(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        quality: u8,
        out: &mut Vec<u8>,
    ) -> Result<()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipelineConfig {
    pub max_width: u32,
    pub max_height: u32,
    pub quality: u8,
    pub max_fps: u32,
}

impl PipelineConfig {
    pub fn min_frame_interval(&self) -> Duration {
        let fps = self.max_fps.clamp(1, 60);
        Duration::from_nanos(1_000_000_000 / u64::from(fps))
    }
}

#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub frame_id: u32,
    pub width: u32,
    pub height: u32,
    /// Complete binary wire frame (14-byte header + encoded payload) shared zero-copy across viewers.
    pub wire_bytes: Bytes,
    /// Raw encoded payload length (excluding the 14-byte wire header).
    pub payload_len: usize,
}

#[derive(Debug, Clone)]
pub struct H264Frame {
    pub width: u32,
    pub height: u32,
    pub is_keyframe: bool,
    pub captured_at: Instant,
    /// Annex-B H.264 access unit (with inline SPS/PPS on IDR keyframes).
    pub annex_b: Arc<[u8]>,
}

#[derive(Debug, Clone, Copy)]
pub struct FrameTimings {
    pub hash_us: u64,
    pub resize_us: u64,
    pub encode_us: u64,
}

impl FrameTimings {
    pub fn total_us(&self) -> u64 {
        self.hash_us + self.resize_us + self.encode_us
    }
}

pub enum ProcessOutcome {
    Encoded {
        frame: Arc<EncodedFrame>,
        timings: FrameTimings,
    },
    SkippedStatic {
        hash_us: u64,
    },
}

/// Computes aspect-ratio-preserving target dimensions fitting inside `(max_width, max_height)`.
/// Never upscales smaller sources. Ensures width/height are >= 2 and even when scaled.
pub fn fit_dimensions(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (0, 0);
    }
    let max_w = max_w.max(2);
    let max_h = max_h.max(2);

    if src_w <= max_w && src_h <= max_h {
        return (src_w, src_h);
    }

    let scale_w = f64::from(max_w) / f64::from(src_w);
    let scale_h = f64::from(max_h) / f64::from(src_h);
    let scale = scale_w.min(scale_h);

    let mut dst_w = (f64::from(src_w) * scale).round() as u32;
    let mut dst_h = (f64::from(src_h) * scale).round() as u32;

    // Snap to even dimensions for clean 4:2:0 chroma subsampling while staying within bounds.
    dst_w = (dst_w & !1).clamp(2, max_w);
    dst_h = (dst_h & !1).clamp(2, max_h);
    (dst_w, dst_h)
}

/// Reusable SIMD BGRA downscaler shared by both JPEG and H.264 encoding paths.
pub struct BgraScaler {
    resizer: Resizer,
    scaled_bgra: Vec<u8>,
}

impl BgraScaler {
    pub fn new() -> Self {
        Self {
            resizer: Resizer::new(),
            scaled_bgra: Vec::new(),
        }
    }

    /// Returns `(dst_w, dst_h, pixels)` where `pixels` borrows either `bgra` (zero-copy if no
    /// downscale is needed) or the internal reusable `scaled_bgra` buffer.
    pub fn scale_if_needed<'a>(
        &'a mut self,
        bgra: &'a [u8],
        src_w: u32,
        src_h: u32,
        max_w: u32,
        max_h: u32,
    ) -> Result<(u32, u32, &'a [u8])> {
        let (dst_w, dst_h) = fit_dimensions(src_w, src_h, max_w, max_h);
        if dst_w == src_w && dst_h == src_h {
            return Ok((dst_w, dst_h, bgra));
        }

        let needed = (dst_w as usize) * (dst_h as usize) * 4;
        if self.scaled_bgra.len() != needed {
            self.scaled_bgra.resize(needed, 0);
        }
        let src_img = ImageRef::new(src_w, src_h, bgra, PixelType::U8x4)
            .context("failed to wrap source BGRA image")?;
        let mut dst_img =
            Image::from_slice_u8(dst_w, dst_h, &mut self.scaled_bgra, PixelType::U8x4)
                .context("failed to wrap destination BGRA buffer")?;
        let opts = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
        self.resizer
            .resize(&src_img, &mut dst_img, Some(&opts))
            .context("SIMD resize failed")?;

        Ok((dst_w, dst_h, &self.scaled_bgra))
    }
}

impl Default for BgraScaler {
    fn default() -> Self {
        Self::new()
    }
}

pub struct FramePipeline<E: VideoEncoder> {
    encoder: E,
    scaler: BgraScaler,
    encoded_payload: Vec<u8>,
    wire_scratch: Vec<u8>,
    last_hash: Option<u64>,
    last_dims: (u32, u32),
    last_config: Option<(u32, u32, u8)>,
    next_frame_id: u32,
}

impl<E: VideoEncoder> FramePipeline<E> {
    pub fn new(encoder: E) -> Self {
        Self {
            encoder,
            scaler: BgraScaler::new(),
            encoded_payload: Vec::with_capacity(128 * 1024),
            wire_scratch: Vec::with_capacity(128 * 1024 + 14),
            last_hash: None,
            last_dims: (0, 0),
            last_config: None,
            next_frame_id: 1,
        }
    }

    /// Encodes already-downscaled BGRA pixels into a wire JPEG frame (used when sharing the
    /// scaled buffer with the H.264 encoder).
    pub fn encode_prescaled(
        &mut self,
        scaled_bgra: &[u8],
        dst_w: u32,
        dst_h: u32,
        timestamp_ms: u64,
        quality: u8,
    ) -> Result<Arc<EncodedFrame>> {
        self.encoded_payload.clear();
        self.encoder
            .encode_bgra(scaled_bgra, dst_w, dst_h, quality, &mut self.encoded_payload)?;

        let frame_id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.wrapping_add(1).max(1);

        let header = BinaryFrameHeader::new(self.encoder.codec(), frame_id, timestamp_ms);
        write_binary_frame(&header, &self.encoded_payload, &mut self.wire_scratch);

        Ok(Arc::new(EncodedFrame {
            frame_id,
            width: dst_w,
            height: dst_h,
            wire_bytes: Bytes::copy_from_slice(&self.wire_scratch),
            payload_len: self.encoded_payload.len(),
        }))
    }

    /// Processes one tightly-packed BGRA8 frame:
    /// 1. XXH3 static frame check (skipped when `force_encode` is true or config/size changed).
    /// 2. SIMD downscale into reusable `scaled_bgra` buffer if source exceeds bounds.
    /// 3. Encode via `VideoEncoder` into reusable `encoded_payload` buffer.
    /// 4. Pack 14-byte wire header + payload into zero-copy `Bytes`.
    pub fn process_bgra(
        &mut self,
        bgra: &[u8],
        src_w: u32,
        src_h: u32,
        timestamp_ms: u64,
        config: PipelineConfig,
        force_encode: bool,
    ) -> Result<ProcessOutcome> {
        let expected_len = (src_w as usize)
            .checked_mul(src_h as usize)
            .and_then(|px| px.checked_mul(4))
            .context("frame dimensions overflow")?;
        anyhow::ensure!(
            bgra.len() == expected_len,
            "BGRA buffer length mismatch: got {}, expected {expected_len} ({src_w}x{src_h})",
            bgra.len()
        );
        anyhow::ensure!(src_w > 0 && src_h > 0, "empty frame dimensions");

        let t0 = Instant::now();
        let hash = xxh3_64(bgra);
        let hash_us = t0.elapsed().as_micros() as u64;

        let cfg_key = (config.max_width, config.max_height, config.quality);
        let same_frame = !force_encode
            && self.last_hash == Some(hash)
            && self.last_dims == (src_w, src_h)
            && self.last_config == Some(cfg_key);

        if same_frame {
            return Ok(ProcessOutcome::SkippedStatic { hash_us });
        }

        let t_resize = Instant::now();
        let (dst_w, dst_h, encode_src) =
            self.scaler
                .scale_if_needed(bgra, src_w, src_h, config.max_width, config.max_height)?;
        let resize_us = t_resize.elapsed().as_micros() as u64;

        let t_encode = Instant::now();
        self.encoded_payload.clear();
        self.encoder.encode_bgra(
            encode_src,
            dst_w,
            dst_h,
            config.quality,
            &mut self.encoded_payload,
        )?;
        let encode_us = t_encode.elapsed().as_micros() as u64;

        let frame_id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.wrapping_add(1).max(1);

        let header = BinaryFrameHeader::new(self.encoder.codec(), frame_id, timestamp_ms);
        write_binary_frame(&header, &self.encoded_payload, &mut self.wire_scratch);

        self.last_hash = Some(hash);
        self.last_dims = (src_w, src_h);
        self.last_config = Some(cfg_key);

        let frame = Arc::new(EncodedFrame {
            frame_id,
            width: dst_w,
            height: dst_h,
            wire_bytes: Bytes::copy_from_slice(&self.wire_scratch),
            payload_len: self.encoded_payload.len(),
        });

        Ok(ProcessOutcome::Encoded {
            frame,
            timings: FrameTimings {
                hash_us,
                resize_us,
                encode_us,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::jpeg::JpegEncoder;
    use crate::protocol::BINARY_HEADER_LEN;

    #[test]
    fn fit_dimensions_preserves_aspect_ratios() {
        // 16:9 1080p -> 720p
        assert_eq!(fit_dimensions(1920, 1080, 1920, 720), (1280, 720));
        // 16:9 1440p -> 720p
        assert_eq!(fit_dimensions(2560, 1440, 1920, 720), (1280, 720));
        // 21:9 ultrawide 3440x1440 -> fits inside 1920x720
        assert_eq!(fit_dimensions(3440, 1440, 1920, 720), (1720, 720));
        // 32:9 super-ultrawide 5120x1440 -> width-limited at 1920
        assert_eq!(fit_dimensions(5120, 1440, 1920, 720), (1920, 540));
        // 9:16 portrait 1080x1920 -> height-limited at 720
        assert_eq!(fit_dimensions(1080, 1920, 1920, 720), (404, 720));
        // Smaller than bounds -> never upscales
        assert_eq!(fit_dimensions(800, 600, 1920, 720), (800, 600));
    }

    #[test]
    fn pipeline_skips_static_frames_and_encodes_valid_jpeg() {
        let mut pipeline = FramePipeline::new(JpegEncoder::new());
        let cfg = PipelineConfig {
            max_width: 1920,
            max_height: 720,
            quality: 75,
            max_fps: 30,
        };

        let mut buf = vec![0u8; 640 * 360 * 4];
        for (i, px) in buf.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = (i % 256) as u8;
            px[1] = ((i / 640) % 256) as u8;
            px[2] = 180;
            px[3] = 255;
        }

        // First frame encodes
        let first = pipeline
            .process_bgra(&buf, 640, 360, 1000, cfg, false)
            .expect("first encode");
        match first {
            ProcessOutcome::Encoded { frame, .. } => {
                assert_eq!(frame.width, 640);
                assert_eq!(frame.height, 360);
                let payload = &frame.wire_bytes[BINARY_HEADER_LEN..];
                assert!(payload.len() > 4);
                assert_eq!(&payload[..2], &[0xFF, 0xD8]); // JPEG SOI
                assert_eq!(&payload[payload.len() - 2..], &[0xFF, 0xD9]); // JPEG EOI
            }
            ProcessOutcome::SkippedStatic { .. } => panic!("first frame must encode"),
        }

        // Identical frame is skipped via XXH3
        let second = pipeline
            .process_bgra(&buf, 640, 360, 1033, cfg, false)
            .expect("second check");
        assert!(matches!(second, ProcessOutcome::SkippedStatic { .. }));

        // Quality change forces re-encode even for identical pixels
        let mut cfg2 = cfg;
        cfg2.quality = 55;
        let third = pipeline
            .process_bgra(&buf, 640, 360, 1066, cfg2, false)
            .expect("third encode");
        assert!(matches!(third, ProcessOutcome::Encoded { .. }));
    }

    #[test]
    fn pipeline_downscales_1080p_to_720p() {
        let mut pipeline = FramePipeline::new(JpegEncoder::new());
        let cfg = PipelineConfig {
            max_width: 1920,
            max_height: 720,
            quality: 75,
            max_fps: 30,
        };
        let buf = vec![128u8; 1920 * 1080 * 4];
        let outcome = pipeline
            .process_bgra(&buf, 1920, 1080, 1000, cfg, false)
            .expect("downscale encode");
        match outcome {
            ProcessOutcome::Encoded { frame, .. } => {
                assert_eq!(frame.width, 1280);
                assert_eq!(frame.height, 720);
            }
            ProcessOutcome::SkippedStatic { .. } => panic!("expected encoded frame"),
        }
    }
}
