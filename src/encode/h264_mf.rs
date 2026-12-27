use std::mem::ManuallyDrop;
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use tracing::{debug, info, warn};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, METransformHaveOutput, METransformNeedInput,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSTARTUP_NOSOCKET, MFShutdown,
    MFStartup, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFVideoFormat_H264,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFTEnumEx, eAVEncCommonRateControlMode_CBR,
    eAVEncH264VProfile_Base,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{Interface, PWSTR};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264BackendKind {
    HardwareGpu,
    SoftwareMf,
}

#[derive(Debug, Clone)]
pub struct H264EncodedUnit {
    pub is_keyframe: bool,
    pub len: usize,
}

/// Computes a balanced LAN Wi-Fi H.264 target bitrate (bits/sec) from resolution, quality, and FPS.
pub fn target_bitrate_bps(width: u32, height: u32, quality: u8, fps: u32) -> u32 {
    let pixels = (width as f64) * (height as f64);
    let ref_pixels = 1280.0 * 720.0;
    let res_scale = (pixels / ref_pixels).clamp(0.35, 3.0);
    let fps_scale = (f64::from(fps.clamp(10, 60)) / 60.0).sqrt().clamp(0.5, 1.0);
    let q_scale = (f64::from(quality.clamp(10, 95)) / 75.0).powf(1.25);
    let bps = 4_500_000.0 * res_scale * fps_scale * q_scale;
    (bps as u32).clamp(600_000, 12_000_000)
}

/// Windows Media Foundation H.264 encoder.
/// Prefers hardware GPU MFTs (NVENC / AMD AMF / Intel QuickSync) and falls back automatically
/// to Windows' built-in synchronous H.264 MFT (`mfh264enc.dll`).
pub struct MfH264Encoder {
    transform: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    codec_api: Option<ICodecAPI>,
    provides_samples: bool,
    output_buf_size: u32,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    stream_start: Option<Instant>,
    last_pts_100ns: i64,
    pending_need_input: bool,
    backend_kind: H264BackendKind,
    backend_name: String,
    nv12_buf: Vec<u8>,
    cached_sps: Option<Vec<u8>>,
    cached_pps: Option<Vec<u8>>,
    scratch_au: Vec<u8>,
}

// SAFETY: MfH264Encoder initializes COM in COINIT_MULTITHREADED (MTA) mode and is owned
// exclusively by a single capture thread (never accessed concurrently; not Sync).
unsafe impl Send for MfH264Encoder {}

impl MfH264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self> {
        let width = (width & !1).max(16);
        let height = (height & !1).max(16);
        let fps = fps.clamp(1, 60);

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                .context("MFStartup failed for Media Foundation H.264 encoder")?;
        }

        // 1. Try hardware GPU H.264 MFTs first (NVENC / AMF / QSV).
        match Self::init_with_flags(
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            H264BackendKind::HardwareGpu,
            width,
            height,
            fps,
            bitrate_bps,
        ) {
            Ok(enc) => {
                info!(
                    name = %enc.backend_name,
                    width,
                    height,
                    fps,
                    bitrate_kbps = bitrate_bps / 1000,
                    "initialized hardware GPU H.264 encoder"
                );
                return Ok(enc);
            }
            Err(err) => {
                warn!("hardware GPU H.264 MFT unavailable ({err}); falling back to software MFT");
            }
        }

        // 2. Fallback to Windows built-in software H.264 MFT.
        let enc = Self::init_with_flags(
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            H264BackendKind::SoftwareMf,
            width,
            height,
            fps,
            bitrate_bps,
        )
        .context("failed to initialize both hardware and software Media Foundation H.264 encoders")?;

        info!(
            name = %enc.backend_name,
            width,
            height,
            fps,
            bitrate_kbps = bitrate_bps / 1000,
            "initialized software Media Foundation H.264 encoder"
        );
        Ok(enc)
    }

    pub fn backend_kind(&self) -> H264BackendKind {
        self.backend_kind
    }

    pub fn backend_name(&self) -> &str {
        &self.backend_name
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn matches_params(&self, width: u32, height: u32, fps: u32, bitrate_bps: u32) -> bool {
        let w = (width & !1).max(16);
        let h = (height & !1).max(16);
        let bitrate_diff = self.bitrate_bps.abs_diff(bitrate_bps);
        self.width == w
            && self.height == h
            && self.fps == fps.clamp(1, 60)
            && bitrate_diff <= (self.bitrate_bps / 5).max(250_000)
    }

    fn init_with_flags(
        flags: MFT_ENUM_FLAG,
        kind: H264BackendKind,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
    ) -> Result<Self> {
        unsafe {
            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_NV12,
            };
            let out_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };

            let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count: u32 = 0;

            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                Some(&in_info),
                Some(&out_info),
                &mut activates_ptr,
                &mut count,
            )
            .context("MFTEnumEx failed")?;

            if count == 0 || activates_ptr.is_null() {
                if !activates_ptr.is_null() {
                    CoTaskMemFree(Some(activates_ptr.cast()));
                }
                return Err(anyhow!("no matching H.264 MFT found"));
            }

            let slice = std::slice::from_raw_parts(activates_ptr, count as usize);
            let mut candidates: Vec<(IMFActivate, String)> = Vec::with_capacity(slice.len());
            for act in slice.iter().flatten() {
                let name = read_friendly_name(act).unwrap_or_else(|| "H.264 MFT".to_string());
                candidates.push((act.clone(), name));
            }
            CoTaskMemFree(Some(activates_ptr.cast()));

            let mut last_err = anyhow!("no H.264 MFT candidate succeeded");
            for (activate, name) in candidates {
                match Self::activate_and_configure(&activate, name.clone(), kind, width, height, fps, bitrate_bps) {
                    Ok(enc) => return Ok(enc),
                    Err(err) => {
                        debug!(mft = %name, "H.264 MFT candidate failed: {err}");
                        last_err = err;
                    }
                }
            }

            Err(last_err)
        }
    }

    unsafe fn activate_and_configure(
        activate: &IMFActivate,
        backend_name: String,
        backend_kind: H264BackendKind,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
    ) -> Result<Self> {
        unsafe {
            let transform: IMFTransform = activate
                .ActivateObject()
                .context("IMFActivate::ActivateObject failed")?;

            // Unlock async MFT if required (most hardware GPU encoders are asynchronous).
            let mut event_gen = None;
            if let Ok(attrs) = transform.GetAttributes()
                && attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0
            {
                attrs
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                    .context("failed to unlock async MFT")?;
                event_gen = Some(
                    transform
                        .cast::<IMFMediaEventGenerator>()
                        .context("async MFT missing IMFMediaEventGenerator")?,
                );
            }

            // Configure low-latency WebRTC-friendly encoding knobs via ICodecAPI (best-effort).
            let codec_api = transform.cast::<ICodecAPI>().ok();
            if let Some(ref api) = codec_api {
                let _ = set_codec_bool(api, &CODECAPI_AVLowLatencyMode, true);
                let _ = set_codec_u32(
                    api,
                    &CODECAPI_AVEncCommonRateControlMode,
                    eAVEncCommonRateControlMode_CBR.0 as u32,
                );
                let _ = set_codec_u32(api, &CODECAPI_AVEncCommonMeanBitRate, bitrate_bps);
                let _ = set_codec_u32(
                    api,
                    &CODECAPI_AVEncCommonMaxBitRate,
                    bitrate_bps.saturating_mul(3) / 2,
                );
                // Tight 250ms VBV buffer avoids oversized IDR UDP bursts over Wi-Fi.
                let _ = set_codec_u32(
                    api,
                    &CODECAPI_AVEncCommonBufferSize,
                    (bitrate_bps / 4).max(150_000),
                );
                let _ = set_codec_u32(api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
                // Long GOP (10s) avoids periodic Wi-Fi keyframe spikes; WebRTC PLI/FIR handles loss recovery.
                let _ = set_codec_u32(api, &CODECAPI_AVEncMPVGOPSize, (fps * 10).max(60));
            }

            // Output type MUST be set before input type for Media Foundation encoders.
            let out_type = build_h264_output_type(width, height, fps, bitrate_bps)?;
            transform
                .SetOutputType(0, &out_type, 0)
                .context("SetOutputType(H264) failed")?;

            let in_type = build_nv12_input_type(width, height, fps)?;
            transform
                .SetInputType(0, &in_type, 0)
                .context("SetInputType(NV12) failed")?;

            let stream_info = transform
                .GetOutputStreamInfo(0)
                .context("GetOutputStreamInfo failed")?;
            let provides_samples =
                (stream_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
            let output_buf_size = stream_info
                .cbSize
                .max((width * height).max(256 * 1024));

            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .context("MFT_MESSAGE_NOTIFY_BEGIN_STREAMING failed")?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .context("MFT_MESSAGE_NOTIFY_START_OF_STREAM failed")?;

            Ok(Self {
                transform,
                event_gen,
                codec_api,
                provides_samples,
                output_buf_size,
                width,
                height,
                fps,
                bitrate_bps,
                stream_start: None,
                last_pts_100ns: -1,
                pending_need_input: false,
                backend_kind,
                backend_name,
                nv12_buf: vec![0u8; (width as usize) * (height as usize) * 3 / 2],
                cached_sps: None,
                cached_pps: None,
                scratch_au: Vec::with_capacity(128 * 1024),
            })
        }
    }

    /// Encodes one tightly-packed BGRA8 frame (`width * height * 4`) into Annex-B H.264 bytes in `out`.
    /// Returns `Ok(Some(H264EncodedUnit))` when an access unit was emitted, or `Ok(None)` if the
    /// encoder buffered an initial warmup frame.
    pub fn encode_bgra(
        &mut self,
        bgra: &[u8],
        force_keyframe: bool,
        out: &mut Vec<u8>,
    ) -> Result<Option<H264EncodedUnit>> {
        let expected = (self.width as usize) * (self.height as usize) * 4;
        anyhow::ensure!(
            bgra.len() == expected,
            "BGRA length mismatch for H.264 encoder: got {}, expected {expected}",
            bgra.len()
        );

        bgra_to_nv12(
            bgra,
            self.width as usize,
            self.height as usize,
            &mut self.nv12_buf,
        );

        out.clear();
        self.scratch_au.clear();

        unsafe {
            if force_keyframe
                && let Some(ref api) = self.codec_api
            {
                let _ = set_codec_u32(api, &CODECAPI_AVEncVideoForceKeyFrame, 1);
            }

            const HNS_PER_SEC: i64 = 10_000_000;
            const MIN_FRAME_STEP_HNS: i64 = 10_000; // 1 ms
            const MAX_FRAME_DUR_HNS: i64 = 1_000_000; // 100 ms

            let now = Instant::now();
            let nominal_dur_100ns = HNS_PER_SEC / i64::from(self.fps.max(1));
            let (pts_100ns, duration_100ns) = match self.stream_start {
                None => {
                    self.stream_start = Some(now);
                    self.last_pts_100ns = 0;
                    (0, nominal_dur_100ns)
                }
                Some(start) => {
                    let elapsed_100ns = (now.duration_since(start).as_nanos() / 100) as i64;
                    let pts = elapsed_100ns.max(self.last_pts_100ns + MIN_FRAME_STEP_HNS);
                    let dur = (pts - self.last_pts_100ns).clamp(MIN_FRAME_STEP_HNS, MAX_FRAME_DUR_HNS);
                    self.last_pts_100ns = pts;
                    (pts, dur)
                }
            };

            let sample = create_nv12_sample(&self.nv12_buf, pts_100ns, duration_100ns)?;

            if let Some(ref event_gen) = self.event_gen {
                // Async MFT loop (hardware GPU): wait for NeedInput -> ProcessInput -> drain HaveOutput.
                if !self.pending_need_input {
                    let mut attempts = 0;
                    while attempts < 16 {
                        attempts += 1;
                        let ev = event_gen
                            .GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                            .context("async MFT GetEvent(wait NeedInput) failed")?;
                        let ev_type = ev.GetType().context("IMFMediaEvent::GetType failed")?;
                        if ev_type == METransformNeedInput.0 as u32 {
                            break;
                        } else if ev_type == METransformHaveOutput.0 as u32 {
                            self.scratch_au.clear();
                            pull_output_sample(
                                &self.transform,
                                self.provides_samples,
                                self.output_buf_size,
                                &mut self.scratch_au,
                            )?;
                        }
                    }
                }
                self.pending_need_input = false;

                self.transform
                    .ProcessInput(0, &sample, 0)
                    .context("async MFT ProcessInput failed")?;

                // Wait for output; if MFT immediately requests another input (1-frame warmup),
                // remember `pending_need_input = true` and return cleanly.
                let mut attempts = 0;
                while attempts < 16 {
                    attempts += 1;
                    let ev = event_gen
                        .GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                        .context("async MFT GetEvent(wait HaveOutput) failed")?;
                    let ev_type = ev.GetType().context("IMFMediaEvent::GetType failed")?;
                    if ev_type == METransformHaveOutput.0 as u32 {
                        // Clear before pulling so two frames are never concatenated into one RTP AU.
                        self.scratch_au.clear();
                        pull_output_sample(
                            &self.transform,
                            self.provides_samples,
                            self.output_buf_size,
                            &mut self.scratch_au,
                        )?;
                        break;
                    } else if ev_type == METransformNeedInput.0 as u32 {
                        self.pending_need_input = true;
                        break;
                    }
                }
            } else {
                // Synchronous MFT path (Windows software H.264 fallback).
                self.transform
                    .ProcessInput(0, &sample, 0)
                    .context("sync MFT ProcessInput failed")?;
                let _ = pull_output_sample(
                    &self.transform,
                    self.provides_samples,
                    self.output_buf_size,
                    &mut self.scratch_au,
                )?;
            }
        }

        if self.scratch_au.is_empty() {
            return Ok(None);
        }

        // Update cached SPS/PPS and guarantee every IDR keyframe carries inline SPS+PPS for WebRTC.
        let (has_sps, has_pps, is_idr) = inspect_and_cache_nalus(
            &self.scratch_au,
            &mut self.cached_sps,
            &mut self.cached_pps,
        );

        if is_idr
            && (!has_sps || !has_pps)
            && let (Some(sps), Some(pps)) = (&self.cached_sps, &self.cached_pps)
        {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(sps);
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(pps);
        }
        out.extend_from_slice(&self.scratch_au);

        Ok(Some(H264EncodedUnit {
            is_keyframe: is_idr,
            len: out.len(),
        }))
    }
}

unsafe fn pull_output_sample(
    transform: &IMFTransform,
    provides_samples: bool,
    output_buf_size: u32,
    dst: &mut Vec<u8>,
) -> Result<bool> {
    unsafe {
        let allocated_sample = if provides_samples {
            None
        } else {
            let sample: IMFSample = MFCreateSample().context("MFCreateSample(out) failed")?;
            let buf: IMFMediaBuffer = MFCreateMemoryBuffer(output_buf_size)
                .context("MFCreateMemoryBuffer(out) failed")?;
            sample.AddBuffer(&buf).context("AddBuffer(out) failed")?;
            Some(sample)
        };

        let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(allocated_sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status: u32 = 0;

        let res = transform.ProcessOutput(0, &mut out_buf, &mut status);

        // Always reclaim ManuallyDrop COM fields so references never leak.
        let out_sample = ManuallyDrop::take(&mut out_buf[0].pSample);
        let _out_events = ManuallyDrop::take(&mut out_buf[0].pEvents);

        match res {
            Ok(()) => {
                if let Some(sample) = out_sample {
                    let media_buf = sample
                        .ConvertToContiguousBuffer()
                        .context("ConvertToContiguousBuffer failed")?;
                    let mut ptr: *mut u8 = std::ptr::null_mut();
                    let mut cur_len: u32 = 0;
                    media_buf
                        .Lock(&mut ptr, None, Some(&mut cur_len))
                        .context("IMFMediaBuffer::Lock(out) failed")?;
                    if !ptr.is_null() && cur_len > 0 {
                        let bytes = std::slice::from_raw_parts(ptr, cur_len as usize);
                        dst.extend_from_slice(bytes);
                    }
                    let _ = media_buf.Unlock();
                }
                Ok(true)
            }
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(false),
            Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                // Refresh output media type and retry once.
                if let Ok(new_type) = transform.GetOutputAvailableType(0, 0) {
                    let _ = transform.SetOutputType(0, &new_type, 0);
                }
                Ok(false)
            }
            Err(err) => Err(anyhow!("IMFTransform::ProcessOutput failed: {err}")),
        }
    }
}

impl Drop for MfH264Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = MFShutdown();
        }
    }
}

unsafe fn build_h264_output_type(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
) -> Result<IMFMediaType> {
    unsafe {
        let mt = MFCreateMediaType().context("MFCreateMediaType(out) failed")?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
        mt.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
        Ok(mt)
    }
}

unsafe fn build_nv12_input_type(width: u32, height: u32, fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let mt = MFCreateMediaType().context("MFCreateMediaType(in) failed")?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
        mt.SetUINT32(&MF_MT_DEFAULT_STRIDE, width)?;
        Ok(mt)
    }
}

unsafe fn create_nv12_sample(nv12: &[u8], pts_100ns: i64, duration_100ns: i64) -> Result<IMFSample> {
    unsafe {
        let sample = MFCreateSample().context("MFCreateSample(in) failed")?;
        let buffer = MFCreateMemoryBuffer(nv12.len() as u32)
            .context("MFCreateMemoryBuffer(in) failed")?;
        let mut dst_ptr: *mut u8 = std::ptr::null_mut();
        buffer
            .Lock(&mut dst_ptr, None, None)
            .context("IMFMediaBuffer::Lock(in) failed")?;
        std::ptr::copy_nonoverlapping(nv12.as_ptr(), dst_ptr, nv12.len());
        buffer.Unlock().context("IMFMediaBuffer::Unlock(in) failed")?;
        buffer
            .SetCurrentLength(nv12.len() as u32)
            .context("SetCurrentLength(in) failed")?;
        sample.AddBuffer(&buffer).context("AddBuffer(in) failed")?;

        let _ = sample.SetSampleTime(pts_100ns);
        let _ = sample.SetSampleDuration(duration_100ns);
        Ok(sample)
    }
}

unsafe fn set_codec_u32(
    api: &ICodecAPI,
    guid: &windows::core::GUID,
    value: u32,
) -> windows::core::Result<()> {
    unsafe {
        let var = VARIANT::from(value);
        api.SetValue(guid, &var)
    }
}

unsafe fn set_codec_bool(
    api: &ICodecAPI,
    guid: &windows::core::GUID,
    value: bool,
) -> windows::core::Result<()> {
    unsafe {
        let var = VARIANT::from(value);
        api.SetValue(guid, &var)
    }
}

unsafe fn read_friendly_name(activate: &IMFActivate) -> Option<String> {
    unsafe {
        let mut ptr = PWSTR::null();
        let mut len: u32 = 0;
        activate
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut ptr, &mut len)
            .ok()?;
        let s = ptr.to_string().ok();
        CoTaskMemFree(Some(ptr.0.cast()));
        s
    }
}

#[inline]
fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

/// Fast BGRA8 -> NV12 (BT.601 studio range) converter into a reusable buffer.
pub fn bgra_to_nv12(bgra: &[u8], width: usize, height: usize, nv12: &mut Vec<u8>) {
    let y_len = width * height;
    let total_len = y_len + (y_len / 2);
    if nv12.len() != total_len {
        nv12.resize(total_len, 0);
    }

    let (y_plane, uv_plane) = nv12.split_at_mut(y_len);
    let stride_bgra = width * 4;

    for row in 0..height {
        let src_row = &bgra[row * stride_bgra..(row + 1) * stride_bgra];
        let y_row = &mut y_plane[row * width..(row + 1) * width];
        for (x, px) in src_row.as_chunks::<4>().0.iter().enumerate() {
            let b = i32::from(px[0]);
            let g = i32::from(px[1]);
            let r = i32::from(px[2]);
            let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            y_row[x] = y.clamp(0, 255) as u8;
        }
    }

    let uv_rows = height / 2;
    let uv_cols = width / 2;
    for row in 0..uv_rows {
        let src0 = &bgra[(row * 2) * stride_bgra..(row * 2 + 1) * stride_bgra];
        let src1 = &bgra[(row * 2 + 1) * stride_bgra..(row * 2 + 2) * stride_bgra];
        let uv_row = &mut uv_plane[row * width..(row + 1) * width];

        for col in 0..uv_cols {
            let i0 = col * 8;
            let i1 = i0 + 4;
            let b = (i32::from(src0[i0])
                + i32::from(src0[i1])
                + i32::from(src1[i0])
                + i32::from(src1[i1])
                + 2)
                >> 2;
            let g = (i32::from(src0[i0 + 1])
                + i32::from(src0[i1 + 1])
                + i32::from(src1[i0 + 1])
                + i32::from(src1[i1 + 1])
                + 2)
                >> 2;
            let r = (i32::from(src0[i0 + 2])
                + i32::from(src0[i1 + 2])
                + i32::from(src1[i0 + 2])
                + i32::from(src1[i1 + 2])
                + 2)
                >> 2;

            let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
            uv_row[col * 2] = u.clamp(0, 255) as u8;
            uv_row[col * 2 + 1] = v.clamp(0, 255) as u8;
        }
    }
}

/// Scans Annex-B NAL units in `au`, caches SPS/PPS payloads, and reports `(has_sps, has_pps, is_idr)`.
fn inspect_and_cache_nalus(
    au: &[u8],
    cached_sps: &mut Option<Vec<u8>>,
    cached_pps: &mut Option<Vec<u8>>,
) -> (bool, bool, bool) {
    let mut has_sps = false;
    let mut has_pps = false;
    let mut is_idr = false;

    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i + 3 <= au.len() {
        if i + 4 <= au.len() && au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 0 && au[i + 3] == 1 {
            starts.push((i, i + 4));
            i += 4;
        } else if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            starts.push((i, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }

    for idx in 0..starts.len() {
        let payload_start = starts[idx].1;
        let payload_end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            au.len()
        };
        if payload_start >= payload_end {
            continue;
        }
        let nalu = &au[payload_start..payload_end];
        match nalu[0] & 0x1F {
            7 => {
                has_sps = true;
                *cached_sps = Some(nalu.to_vec());
            }
            8 => {
                has_pps = true;
                *cached_pps = Some(nalu.to_vec());
            }
            5 => {
                is_idr = true;
            }
            _ => {}
        }
    }

    (has_sps, has_pps, is_idr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mf_h264_encodes_annex_b_frames_with_keyframe() {
        let width = 640u32;
        let height = 360u32;
        let mut enc = MfH264Encoder::new(width, height, 60, 2_500_000)
            .expect("Media Foundation H.264 encoder must initialize on Windows");

        let mut bgra = vec![0u8; (width * height * 4) as usize];
        let mut out = Vec::new();
        let mut emitted = 0usize;
        let mut saw_initial_kf = false;
        let mut saw_forced_kf = false;

        for frame_idx in 0..8u8 {
            for (i, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                px[0] = ((i % 256) as u8).wrapping_add(frame_idx.wrapping_mul(17));
                px[1] = (((i / width as usize) % 256) as u8).wrapping_add(frame_idx.wrapping_mul(9));
                px[2] = 160;
                px[3] = 255;
            }
            let force_kf = frame_idx == 0 || frame_idx == 5;
            if let Some(unit) = enc.encode_bgra(&bgra, force_kf, &mut out).expect("encode") {
                emitted += 1;
                assert!(unit.len > 16);
                // Must start with Annex-B start code (00 00 00 01 or 00 00 01)
                assert!(
                    out.starts_with(&[0, 0, 0, 1]) || out.starts_with(&[0, 0, 1]),
                    "H.264 output must be Annex-B framed"
                );
                if unit.is_keyframe {
                    if frame_idx < 5 {
                        saw_initial_kf = true;
                    } else {
                        saw_forced_kf = true;
                    }
                }
            }
        }

        assert!(emitted >= 5, "expected encoded H.264 frames, got {emitted}");
        assert!(saw_initial_kf, "expected initial IDR keyframe");
        assert!(saw_forced_kf, "expected forced IDR keyframe on frame 5+");
    }

    #[test]
    fn bgra_to_nv12_expected_size() {
        let bgra = vec![128u8; 320 * 180 * 4];
        let mut nv12 = Vec::new();
        bgra_to_nv12(&bgra, 320, 180, &mut nv12);
        assert_eq!(nv12.len(), 320 * 180 * 3 / 2);
    }

    #[test]
    fn mf_h264_emits_one_slice_per_access_unit() {
        let width = 640u32;
        let height = 360u32;
        let mut enc = MfH264Encoder::new(width, height, 60, 2_500_000).unwrap();
        let mut bgra = vec![0u8; (width * height * 4) as usize];
        let mut out = Vec::new();
        let mut emitted = 0usize;

        for f in 0..12u8 {
            for (i, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                px[0] = ((i % 251) as u8).wrapping_add(f.wrapping_mul(13));
                px[1] = (((i / width as usize) % 251) as u8).wrapping_add(f.wrapping_mul(7));
                px[2] = 128;
                px[3] = 255;
            }
            if enc.encode_bgra(&bgra, f == 0, &mut out).unwrap().is_some() {
                emitted += 1;
                let mut vcl_count = 0usize;
                let mut i = 0;
                while i + 4 <= out.len() {
                    if out[i] == 0 && out[i + 1] == 0 && out[i + 2] == 0 && out[i + 3] == 1 {
                        if i + 4 < out.len() && (1..=5).contains(&(out[i + 4] & 0x1F)) {
                            vcl_count += 1;
                        }
                        i += 4;
                    } else if out[i] == 0 && out[i + 1] == 0 && out[i + 2] == 1 {
                        if i + 3 < out.len() && (1..=5).contains(&(out[i + 3] & 0x1F)) {
                            vcl_count += 1;
                        }
                        i += 3;
                    } else {
                        i += 1;
                    }
                }
                assert_eq!(vcl_count, 1, "each H.264 access unit must contain exactly one VCL slice");
            }
        }
        assert!(emitted >= 10);
    }
}
