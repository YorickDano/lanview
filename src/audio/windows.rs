use std::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use tracing::{debug, info, warn};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, PROPERTYKEY, RPC_E_CHANGED_MODE, WAIT_OBJECT_0,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE,
    EDataFlow, ERole, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::{
    SPEAKER_FRONT_LEFT, SPEAKER_FRONT_RIGHT, WAVE_FORMAT_EXTENSIBLE,
};
use windows::Win32::Media::Multimedia::{
    KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{PCWSTR, implement};

use crate::audio::{
    AudioCapturer, AudioChunk, AudioDeviceInfo, CHANNELS, CaptureStopReason, SAMPLE_RATE,
};

/// 40 ms shared-mode loopback buffer in 100-ns units.
const BUFFER_DURATION_HNS: i64 = 400_000;
/// 20 ms wait timeout so silence gaps and stop signals are handled promptly.
const EVENT_WAIT_TIMEOUT_MS: u32 = 20;
const POLL_INTERVAL: Duration = Duration::from_millis(10);

pub struct WindowsAudioCapturer;

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(anyhow!("CoInitializeEx failed: {hr:?}"))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

struct EventHandle(HANDLE);

impl EventHandle {
    fn create_auto_reset() -> Result<Self> {
        let h = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .context("CreateEventW failed for WASAPI loopback")?;
        Ok(Self(h))
    }
}

impl Drop for EventHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct AudioClientStopGuard<'a>(&'a IAudioClient);

impl Drop for AudioClientStopGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.Stop();
        }
    }
}

struct CoTaskMemGuard<T>(*mut T);

impl<T> Drop for CoTaskMemGuard<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0.cast())) };
        }
    }
}

#[implement(IMMNotificationClient)]
struct DefaultDeviceNotifier {
    device_changed: Arc<AtomicBool>,
}

impl IMMNotificationClient_Impl for DefaultDeviceNotifier_Impl {
    fn OnDeviceStateChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _dwnewstate: windows::Win32::Media::Audio::DEVICE_STATE,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eRender && role == eConsole {
            self.device_changed.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

struct NotificationRegistration<'a> {
    enumerator: &'a IMMDeviceEnumerator,
    client: IMMNotificationClient,
}

impl Drop for NotificationRegistration<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .enumerator
                .UnregisterEndpointNotificationCallback(&self.client);
        }
    }
}

fn device_id(device: &IMMDevice) -> Result<String> {
    let raw = unsafe { device.GetId() }.context("IMMDevice::GetId failed")?;
    let _guard = CoTaskMemGuard(raw.0);
    let id = unsafe { raw.to_string() }.context("invalid UTF-16 device ID")?;
    Ok(id)
}

fn device_friendly_name(device: &IMMDevice) -> String {
    let Ok(store) = (unsafe { device.OpenPropertyStore(STGM_READ) }) else {
        return "Unknown Audio Device".to_string();
    };
    let Ok(prop) = (unsafe { store.GetValue(&PKEY_Device_FriendlyName) }) else {
        return "Unknown Audio Device".to_string();
    };
    let s = prop.to_string();
    if s.trim().is_empty() {
        "Unknown Audio Device".to_string()
    } else {
        s
    }
}

fn desired_stereo_f32_format() -> WAVEFORMATEXTENSIBLE {
    let block_align = CHANNELS * (size_of::<f32>() as u16);
    let avg_bytes_per_sec = SAMPLE_RATE * u32::from(block_align);
    let ext_size = (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: CHANNELS,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: avg_bytes_per_sec,
            nBlockAlign: block_align,
            wBitsPerSample: 32,
            cbSize: ext_size,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 32,
        },
        dwChannelMask: SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT,
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    }
}

unsafe fn mix_format_matches_target(mix: *const WAVEFORMATEX) -> bool {
    if mix.is_null() {
        return false;
    }
    let fmt = unsafe { &*mix };
    if fmt.nSamplesPerSec != SAMPLE_RATE || fmt.nChannels != CHANNELS || fmt.wBitsPerSample != 32 {
        return false;
    }
    let tag = u32::from(fmt.wFormatTag);
    if tag == WAVE_FORMAT_IEEE_FLOAT {
        return true;
    }
    if tag == WAVE_FORMAT_EXTENSIBLE
        && usize::from(fmt.cbSize) >= size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()
    {
        let ext = unsafe { &*(mix as *const WAVEFORMATEXTENSIBLE) };
        let sub = unsafe { std::ptr::addr_of!(ext.SubFormat).read_unaligned() };
        return sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
    }
    false
}

fn active_render_devices(enumerator: &IMMDeviceEnumerator) -> Result<Vec<IMMDevice>> {
    let collection = unsafe {
        enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .context("EnumAudioEndpoints failed")?
    };
    let count = unsafe { collection.GetCount() }.context("IMMDeviceCollection::GetCount")?;
    let mut devices = Vec::with_capacity(count as usize);
    for idx in 0..count {
        devices.push(unsafe { collection.Item(idx) }.context("IMMDeviceCollection::Item")?);
    }
    Ok(devices)
}

fn select_device(
    enumerator: &IMMDeviceEnumerator,
    device_filter: Option<&str>,
) -> Result<(IMMDevice, String)> {
    if let Some(needle) = device_filter.map(str::trim).filter(|s| !s.is_empty()) {
        let needle_lower = needle.to_lowercase();
        for dev in active_render_devices(enumerator)? {
            let name = device_friendly_name(&dev);
            if name.to_lowercase().contains(&needle_lower) {
                return Ok((dev, name));
            }
        }
        return Err(anyhow!(
            "no active playback audio device matching \"{needle}\""
        ));
    }

    let dev = unsafe {
        enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .context("no default Windows playback audio device available")?
    };
    let name = device_friendly_name(&dev);
    Ok((dev, name))
}

fn drain_capture_packets(
    capture_client: &IAudioCaptureClient,
    on_chunk: &mut dyn FnMut(AudioChunk<'_>),
) -> windows::core::Result<bool> {
    let mut got_any_packet = false;
    loop {
        let next_frames = unsafe { capture_client.GetNextPacketSize() }?;
        if next_frames == 0 {
            break;
        }

        let mut data_ptr = std::ptr::null_mut();
        let mut num_frames = 0u32;
        let mut flags = 0u32;
        unsafe {
            capture_client.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)?;
        }

        got_any_packet = true;
        if num_frames > 0 {
            let is_silent =
                (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null();
            if is_silent {
                on_chunk(AudioChunk::Silent {
                    frames: num_frames as usize,
                });
            } else {
                let sample_count = (num_frames as usize) * usize::from(CHANNELS);
                let samples =
                    unsafe { std::slice::from_raw_parts(data_ptr.cast::<f32>(), sample_count) };
                on_chunk(AudioChunk::Samples(samples));
            }
        }

        unsafe { capture_client.ReleaseBuffer(num_frames) }?;
    }
    Ok(got_any_packet)
}

impl AudioCapturer for WindowsAudioCapturer {
    fn enumerate_devices(&self) -> Result<Vec<AudioDeviceInfo>> {
        let _com = ComGuard::init()?;
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .context("failed to create MMDeviceEnumerator")?;

        let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .ok()
            .and_then(|d| device_id(&d).ok());

        let devices = active_render_devices(&enumerator)?;
        let mut out = Vec::with_capacity(devices.len());

        for dev in devices {
            let id = device_id(&dev).unwrap_or_default();
            let name = device_friendly_name(&dev);
            let is_default = default_id.as_deref() == Some(id.as_str());
            out.push(AudioDeviceInfo {
                id,
                name,
                is_default,
            });
        }

        Ok(out)
    }

    fn run_capture(
        &self,
        device_filter: Option<&str>,
        stop_flag: Arc<AtomicBool>,
        on_chunk: &mut dyn FnMut(AudioChunk<'_>),
    ) -> Result<CaptureStopReason> {
        let _com = ComGuard::init()?;
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .context("failed to create MMDeviceEnumerator")?;

        let normalized_filter = device_filter.map(str::trim).filter(|s| !s.is_empty());
        let device_changed = Arc::new(AtomicBool::new(false));
        let _notifier_reg = if normalized_filter.is_none() {
            let client: IMMNotificationClient = DefaultDeviceNotifier {
                device_changed: Arc::clone(&device_changed),
            }
            .into();
            unsafe {
                enumerator
                    .RegisterEndpointNotificationCallback(&client)
                    .ok()
                    .map(|()| NotificationRegistration {
                        enumerator: &enumerator,
                        client,
                    })
            }
        } else {
            None
        };

        let (device, dev_name) = select_device(&enumerator, normalized_filter)?;
        let mut audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
            .context("failed to activate WASAPI IAudioClient")?;

        let mix_ptr = unsafe { audio_client.GetMixFormat() }
            .context("IAudioClient::GetMixFormat failed")?;
        let _mix_guard = CoTaskMemGuard(mix_ptr);
        let native_matches = unsafe { mix_format_matches_target(mix_ptr) };

        let target_wfx = desired_stereo_f32_format();
        let (init_format_ptr, base_flags) = if native_matches {
            (mix_ptr as *const WAVEFORMATEX, AUDCLNT_STREAMFLAGS_LOOPBACK)
        } else {
            (
                &target_wfx.Format as *const WAVEFORMATEX,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            )
        };

        // Prefer event-driven loopback; fall back to polling on a fresh IAudioClient if a driver rejects EVENTCALLBACK.
        let event_handle = {
            let ev_res = unsafe {
                audio_client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    base_flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    BUFFER_DURATION_HNS,
                    0,
                    init_format_ptr,
                    None,
                )
            };
            match ev_res {
                Ok(()) => {
                    let ev = EventHandle::create_auto_reset()?;
                    unsafe { audio_client.SetEventHandle(ev.0) }
                        .context("IAudioClient::SetEventHandle failed")?;
                    Some(ev)
                }
                Err(ev_err) => {
                    debug!(
                        ?ev_err,
                        "event-driven WASAPI loopback init failed; activating fresh client in polling mode"
                    );
                    audio_client = unsafe { device.Activate(CLSCTX_ALL, None) }
                        .context("failed to re-activate WASAPI IAudioClient for polling mode")?;
                    unsafe {
                        audio_client
                            .Initialize(
                                AUDCLNT_SHAREMODE_SHARED,
                                base_flags,
                                BUFFER_DURATION_HNS,
                                0,
                                init_format_ptr,
                                None,
                            )
                            .context("IAudioClient::Initialize failed for loopback capture")?;
                    }
                    None
                }
            }
        };

        let capture_client: IAudioCaptureClient = unsafe { audio_client.GetService() }
            .context("IAudioClient::GetService(IAudioCaptureClient) failed")?;

        unsafe { audio_client.Start() }.context("IAudioClient::Start failed")?;
        let _stop_guard = AudioClientStopGuard(&audio_client);

        info!(
            device = %dev_name,
            native_48k_f32 = native_matches,
            event_driven = event_handle.is_some(),
            "WASAPI loopback capture started"
        );

        let mut silent_poll_ticks = 0u32;

        loop {
            if stop_flag.load(Ordering::Relaxed) {
                return Ok(CaptureStopReason::Stopped);
            }
            if device_changed.load(Ordering::Relaxed) {
                info!("Windows default audio playback device changed; reconnecting loopback");
                return Ok(CaptureStopReason::DeviceChanged);
            }

            let timed_out = if let Some(ref ev) = event_handle {
                let wait = unsafe { WaitForSingleObject(ev.0, EVENT_WAIT_TIMEOUT_MS) };
                wait != WAIT_OBJECT_0
            } else {
                thread::sleep(POLL_INTERVAL);
                false
            };

            let got_any_packet = match drain_capture_packets(&capture_client, on_chunk) {
                Ok(got) => got,
                Err(err) if err.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                    warn!("WASAPI audio endpoint invalidated; reopening");
                    return Ok(CaptureStopReason::DeviceChanged);
                }
                Err(err) => return Err(err).context("WASAPI packet capture failed"),
            };

            if !got_any_packet {
                if timed_out {
                    on_chunk(AudioChunk::IdleTick);
                } else {
                    // Polling mode runs at 10ms; emit one 20ms idle tick every two empty polls.
                    silent_poll_ticks += 1;
                    if silent_poll_ticks >= 2 {
                        silent_poll_ticks = 0;
                        on_chunk(AudioChunk::IdleTick);
                    }
                }
            } else {
                silent_poll_ticks = 0;
            }
        }
    }
}
