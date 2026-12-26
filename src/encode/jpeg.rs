use anyhow::{Context, Result};
use jpeg_encoder::{ColorType, Encoder};

use crate::encode::VideoEncoder;
use crate::protocol::Codec;

/// Pure-Rust SIMD-accelerated JPEG encoder operating directly on BGRA8 buffers.
#[derive(Debug, Default)]
pub struct JpegEncoder;

impl JpegEncoder {
    pub fn new() -> Self {
        Self
    }
}

impl VideoEncoder for JpegEncoder {
    fn codec(&self) -> Codec {
        Codec::Jpeg
    }

    fn encode_bgra(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        quality: u8,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        out.clear();
        let w = u16::try_from(width).context("frame width exceeds JPEG u16 limit")?;
        let h = u16::try_from(height).context("frame height exceeds JPEG u16 limit")?;
        let encoder = Encoder::new(out, quality.clamp(10, 95));
        encoder
            .encode(bgra, w, h, ColorType::Bgra)
            .context("JPEG encoding failed")?;
        Ok(())
    }
}
