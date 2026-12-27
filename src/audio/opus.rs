use std::sync::Arc;
use std::time::Instant;

use anyhow::{Result, anyhow};
use rusty_opus::{Application, OpusEncoder};

use crate::audio::{CHANNELS, FRAME_SAMPLES, INTERLEAVED_FRAME_LEN, OpusPacket, SAMPLE_RATE};

/// Number of 20 ms trailing silent frames to flush before entering DTX/idle pause (100 ms).
const SILENCE_TAIL_FRAMES: u8 = 5;
const MAX_OPUS_PACKET_BYTES: usize = 1500;
/// Assumed Wi-Fi packet loss percentage to activate Opus in-band FEC (LBRR).
const INBAND_FEC_LOSS_PERC: i32 = 5;

fn build_opus_encoder(bitrate_kbps: u32) -> Result<OpusEncoder> {
    let clamped_kbps = bitrate_kbps.clamp(32, 256);
    let mut encoder =
        OpusEncoder::new(SAMPLE_RATE as i32, usize::from(CHANNELS), Application::Audio)
            .map_err(|e| anyhow!("failed to create Opus encoder: {e:?}"))?;
    encoder.bitrate_bps = (clamped_kbps * 1000) as i32;
    encoder.use_inband_fec = true;
    encoder.packet_loss_perc = INBAND_FEC_LOSS_PERC;
    Ok(encoder)
}

/// Accumulates arbitrary-sized 48 kHz interleaved stereo f32 chunks into exact 20 ms
/// (960 samples/ch) Opus packets using a pure-Rust encoder.
pub struct OpusFrameEncoder {
    bitrate_kbps: u32,
    encoder: OpusEncoder,
    fifo: Vec<f32>,
    out_buf: Vec<u8>,
    trailing_silence_frames: u8,
    in_silence: bool,
    pending_resume: bool,
}

impl OpusFrameEncoder {
    pub fn new(bitrate_kbps: u32) -> Result<Self> {
        let clamped_kbps = bitrate_kbps.clamp(32, 256);
        let encoder = build_opus_encoder(clamped_kbps)?;

        Ok(Self {
            bitrate_kbps: clamped_kbps,
            encoder,
            fifo: Vec::with_capacity(INTERLEAVED_FRAME_LEN * 4),
            out_buf: vec![0u8; MAX_OPUS_PACKET_BYTES],
            trailing_silence_frames: SILENCE_TAIL_FRAMES,
            in_silence: true,
            pending_resume: true,
        })
    }

    pub fn reset(&mut self) {
        self.fifo.clear();
        self.trailing_silence_frames = SILENCE_TAIL_FRAMES;
        self.in_silence = true;
        self.pending_resume = true;
        if let Ok(fresh) = build_opus_encoder(self.bitrate_kbps) {
            self.encoder = fresh;
        }
    }

    /// Feeds interleaved stereo f32 PCM samples at 48 kHz and emits 0 or more 20 ms Opus packets.
    pub fn push_samples(
        &mut self,
        interleaved_f32: &[f32],
        now: Instant,
        mut emit: impl FnMut(OpusPacket),
    ) -> Result<()> {
        if interleaved_f32.is_empty() {
            return Ok(());
        }

        // Detect near-digital-silence buffers so pure zero streams still suspend cleanly.
        let mut has_signal = false;
        let start_len = self.fifo.len();
        self.fifo.reserve(interleaved_f32.len());
        for &raw in interleaved_f32 {
            let s = if raw.is_finite() {
                raw.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            if s.abs() > 1e-6 {
                has_signal = true;
            }
            self.fifo.push(s);
        }

        if !has_signal {
            // Roll back and route through silence path so we don't keep streaming dead air forever.
            self.fifo.truncate(start_len);
            let frames = interleaved_f32.len() / (CHANNELS as usize);
            return self.push_silence(frames, now, emit);
        }

        // Transition out of silence immediately even if this chunk is shorter than 20 ms (e.g. 10 ms
        // WASAPI period), so a subsequent silent chunk flushes the buffered signal instead of dropping it.
        if self.in_silence {
            self.in_silence = false;
            self.pending_resume = true;
        }
        self.trailing_silence_frames = 0;
        self.drain_frames(now, &mut emit)
    }

    /// Handles silent WASAPI buffers or 20 ms idle timeouts when no Windows app is playing sound.
    /// Emits up to 100 ms of zero-padded tail frames so audio decays smoothly, then stops sending
    /// until signal resumes.
    pub fn push_silence(
        &mut self,
        frames: usize,
        now: Instant,
        mut emit: impl FnMut(OpusPacket),
    ) -> Result<()> {
        if self.in_silence {
            return Ok(());
        }

        let needed_samples = frames.saturating_mul(CHANNELS as usize);
        self.fifo
            .resize(self.fifo.len().saturating_add(needed_samples), 0.0);

        while self.fifo.len() >= INTERLEAVED_FRAME_LEN {
            if self.trailing_silence_frames >= SILENCE_TAIL_FRAMES {
                self.fifo.clear();
                self.in_silence = true;
                self.pending_resume = true;
                break;
            }
            self.encode_one_frame(now, &mut emit)?;
            self.trailing_silence_frames += 1;
        }

        if self.trailing_silence_frames >= SILENCE_TAIL_FRAMES {
            self.fifo.clear();
            self.in_silence = true;
            self.pending_resume = true;
        }

        Ok(())
    }

    pub fn on_idle_tick(&mut self, now: Instant, emit: impl FnMut(OpusPacket)) -> Result<()> {
        self.push_silence(FRAME_SAMPLES, now, emit)
    }

    fn drain_frames(&mut self, now: Instant, emit: &mut impl FnMut(OpusPacket)) -> Result<()> {
        while self.fifo.len() >= INTERLEAVED_FRAME_LEN {
            self.encode_one_frame(now, emit)?;
        }
        Ok(())
    }

    fn encode_one_frame(&mut self, now: Instant, emit: &mut impl FnMut(OpusPacket)) -> Result<()> {
        let len = self
            .encoder
            .encode(
                &self.fifo[..INTERLEAVED_FRAME_LEN],
                FRAME_SAMPLES,
                &mut self.out_buf,
            )
            .map_err(|e| anyhow!("Opus encode failed: {e:?}"))?;

        self.fifo.drain(..INTERLEAVED_FRAME_LEN);

        if len > 0 {
            let is_resume = self.pending_resume;
            self.pending_resume = false;
            emit(OpusPacket {
                captured_at: now,
                samples: FRAME_SAMPLES as u32,
                is_resume,
                data: Arc::from(&self.out_buf[..len]),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_opus::OpusDecoder;

    #[test]
    fn opus_fifo_encodes_uneven_chunks_and_decodes_440hz_tone() {
        let mut enc = OpusFrameEncoder::new(96).expect("encoder init");
        let mut dec =
            OpusDecoder::new(SAMPLE_RATE as i32, usize::from(CHANNELS)).expect("decoder init");

        // Generate 100 ms (4800 stereo frames = 5 Opus packets) of 440 Hz stereo sine wave.
        let total_frames = FRAME_SAMPLES * 5;
        let mut pcm = Vec::with_capacity(total_frames * 2);
        for i in 0..total_frames {
            let t = (i as f32) / (SAMPLE_RATE as f32);
            let left = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.5;
            let right = (2.0 * std::f32::consts::PI * 880.0 * t).sin() * 0.5;
            pcm.push(left);
            pcm.push(right);
        }

        // Feed in uneven chunk sizes (448, 512, 1000 stereo frames) to exercise FIFO framing.
        let chunk_frames = [448usize, 512, 1000, 777, 2063];
        let mut offset = 0usize;
        let mut packets = Vec::new();
        let now = Instant::now();
        for frames in chunk_frames {
            let end = (offset + frames * 2).min(pcm.len());
            enc.push_samples(&pcm[offset..end], now, |pkt| packets.push(pkt))
                .expect("encode chunk");
            offset = end;
        }

        assert_eq!(packets.len(), 5, "4800 stereo frames must emit 5 x 20ms packets");
        assert!(packets[0].is_resume, "first packet after silence must flag resume");
        assert!(!packets[1].is_resume, "subsequent continuous packets must not flag resume");

        // Decode last packet and verify non-trivial acoustic energy is preserved.
        let mut decoded = vec![0.0f32; INTERLEAVED_FRAME_LEN];
        let mut total_energy = 0.0f32;
        for pkt in &packets {
            assert!(!pkt.data.is_empty());
            let n = dec
                .decode(&pkt.data, FRAME_SAMPLES, &mut decoded)
                .expect("decode opus packet");
            assert_eq!(n, FRAME_SAMPLES);
            total_energy += decoded.iter().map(|s| s * s).sum::<f32>();
        }
        assert!(
            total_energy > 100.0,
            "decoded 440Hz/880Hz stereo tone should retain strong energy, got {total_energy}"
        );
    }

    #[test]
    fn silence_flushes_tail_then_suspends_until_resume() {
        let mut enc = OpusFrameEncoder::new(96).expect("encoder init");
        let now = Instant::now();
        let active = vec![0.25f32; INTERLEAVED_FRAME_LEN];
        let mut packets = Vec::new();

        enc.push_samples(&active, now, |p| packets.push(p)).unwrap();
        assert_eq!(packets.len(), 1);
        assert!(packets[0].is_resume);

        // 10 idle ticks -> emits exactly SILENCE_TAIL_FRAMES (5) tail packets then stops.
        let mut tail_count = 0usize;
        for _ in 0..10 {
            enc.on_idle_tick(now, |_| tail_count += 1).unwrap();
        }
        assert_eq!(tail_count, usize::from(SILENCE_TAIL_FRAMES));

        // Next active frame must mark is_resume = true again.
        let mut resumed = Vec::new();
        enc.push_samples(&active, now, |p| resumed.push(p)).unwrap();
        assert_eq!(resumed.len(), 1);
        assert!(resumed[0].is_resume);
    }

    #[test]
    fn short_10ms_active_chunk_before_silence_is_flushed_not_trapped() {
        let mut enc = OpusFrameEncoder::new(96).expect("encoder init");
        let now = Instant::now();
        // 10 ms active WASAPI chunk (480 stereo frames = 960 f32 samples < 1920).
        let short_active = vec![0.35f32; INTERLEAVED_FRAME_LEN / 2];
        let mut packets = Vec::new();

        enc.push_samples(&short_active, now, |p| packets.push(p))
            .unwrap();
        assert!(
            packets.is_empty(),
            "10 ms chunk alone is smaller than 20 ms frame"
        );

        // Following silent chunk must flush the pending 10 ms audio with is_resume = true
        // rather than silently returning because in_silence stayed true.
        enc.push_silence(FRAME_SAMPLES / 2, now, |p| packets.push(p))
            .unwrap();
        assert_eq!(packets.len(), 1, "buffered 10 ms audio must be flushed");
        assert!(
            packets[0].is_resume,
            "flushed frame after silence must flag resume"
        );
    }
}
