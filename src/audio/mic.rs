use crate::audio::loopback::{
    decode_and_remix_to_f32, parse_mix_format, AudioCaptureSource, EventHandle, LinearResampler,
    MixFormatInfo, PcmChunk,
};
use crate::types::{MediaClock, TICKS_PER_MS};
use anyhow::{bail, Context, Result};
use log::{debug, info, warn};
use std::ffi::c_void;
use std::ptr;
use std::time::Duration;
use windows::core::PCWSTR;
use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Threading::WaitForSingleObject;

struct ActiveMicSession {
    audio_client: IAudioClient,
    capture_client: IAudioCaptureClient,
    event: Option<EventHandle>,
    mix_format: MixFormatInfo,
    resampler: LinearResampler,
    started: bool,
}

impl Drop for ActiveMicSession {
    fn drop(&mut self) {
        if self.started {
            unsafe {
                let _ = self.audio_client.Stop();
            }
        }
    }
}

/// Windows WASAPI Microphone capture source (`IMMDeviceEnumerator` -> `eCapture` endpoint).
///
/// Supports selecting a specific device by endpoint ID (falling back gracefully to the
/// default `eCapture` `eConsole` endpoint if the requested device is missing or disconnected),
/// event-driven capture with polling fallback, transparent format decoding & channel remixing
/// (e.g. mono mic -> stereo), streaming resampling to the target sample rate, and automatic
/// recovery on `AUDCLNT_E_DEVICE_INVALIDATED`.
pub struct WasapiMicSource {
    track_id: u8,
    name: String,
    device_id: Option<String>,
    target_sample_rate: u32,
    target_channels: u16,
    clock: MediaClock,
    session: Option<ActiveMicSession>,
    /// Reusable scratch buffer for float32 remixed frames (avoids per-packet heap churn).
    f32_scratch: Vec<f32>,
    /// Reusable scratch buffer for one decoded input frame before channel remixing.
    frame_scratch: Vec<f32>,
}

// COM objects in WasapiMicSource are created and used on the dedicated MTA mic capture thread.
unsafe impl Send for WasapiMicSource {}

impl WasapiMicSource {
    /// Open a Windows WASAPI capture endpoint (`eCapture`).
    ///
    /// If `device_id` is `Some(id)`, attempts to open that specific endpoint via
    /// `IMMDeviceEnumerator::GetDevice(PCWSTR)`. If the device is missing or cannot be
    /// initialized, logs a warning and falls back to the default `eCapture` `eConsole`
    /// endpoint.
    ///
    /// Caller must have initialized COM (`CoInitializeEx(..., COINIT_MULTITHREADED)`)
    /// on the current thread.
    pub fn open(
        device_id: Option<String>,
        target_sample_rate: u32,
        target_channels: u16,
        clock: MediaClock,
    ) -> Result<Self> {
        let normalized_id = device_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let session = Self::create_session(
            normalized_id.as_deref(),
            target_sample_rate,
            target_channels,
        )?;

        info!(
            "WASAPI microphone opened (device_id={}): device={}Hz {}ch {:?} -> target={}Hz {}ch (event_driven={})",
            normalized_id.as_deref().unwrap_or("<default>"),
            session.mix_format.sample_rate,
            session.mix_format.channels,
            session.mix_format.encoding,
            target_sample_rate,
            target_channels,
            session.event.is_some(),
        );

        Ok(Self {
            track_id: u8::MAX,
            name: "Microphone".to_string(),
            device_id: normalized_id,
            target_sample_rate,
            target_channels,
            clock,
            session: Some(session),
            f32_scratch: Vec::with_capacity(4096),
            frame_scratch: Vec::with_capacity(8),
        })
    }

    fn create_session(
        device_id: Option<&str>,
        target_sample_rate: u32,
        target_channels: u16,
    ) -> Result<ActiveMicSession> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .context("CoCreateInstance(MMDeviceEnumerator) failed for microphone")?;

            if let Some(id) = device_id {
                let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
                match enumerator.GetDevice(PCWSTR(wide.as_ptr())) {
                    Ok(device) => {
                        match Self::init_session_for_device(
                            &device,
                            target_sample_rate,
                            target_channels,
                        ) {
                            Ok(session) => return Ok(session),
                            Err(e) => {
                                warn!(
                                    "Configured microphone device '{}' failed to initialize ({e:#}); falling back to default capture device",
                                    id
                                );
                            }
                        }
                    }
                    Err(e) => {
                        warn!(
                            "Configured microphone device '{}' not found ({e:?}); falling back to default capture device",
                            id
                        );
                    }
                }
            }

            let default_device = enumerator
                .GetDefaultAudioEndpoint(eCapture, eConsole)
                .context("GetDefaultAudioEndpoint(eCapture, eConsole) failed")?;
            Self::init_session_for_device(&default_device, target_sample_rate, target_channels)
        }
    }

    unsafe fn init_session_for_device(
        device: &IMMDevice,
        target_sample_rate: u32,
        target_channels: u16,
    ) -> Result<ActiveMicSession> {
        let audio_client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .context("IMMDevice::Activate(IAudioClient) failed for microphone")?;

        let mix_ptr = audio_client
            .GetMixFormat()
            .context("IAudioClient::GetMixFormat failed for microphone")?;
        if mix_ptr.is_null() {
            bail!("IAudioClient::GetMixFormat returned null for microphone");
        }
        let mix_format = parse_mix_format(mix_ptr);

        // Request a 40ms shared-mode buffer (400,000 100ns ticks).
        let buffer_duration_hns: i64 = 40 * TICKS_PER_MS;

        let mut event_handle: Option<EventHandle> = None;
        let event_init = audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            buffer_duration_hns,
            0,
            mix_ptr,
            None,
        );

        let init_res = match event_init {
            Ok(()) => {
                let ev = EventHandle::new_auto_reset()?;
                if let Err(e) = audio_client.SetEventHandle(ev.0) {
                    warn!("Mic IAudioClient::SetEventHandle failed ({e:?}); retrying polling mode");
                    CoTaskMemFree(Some(mix_ptr as *const c_void));
                    return Self::create_polling_session(
                        device,
                        target_sample_rate,
                        target_channels,
                    );
                }
                event_handle = Some(ev);
                Ok(())
            }
            Err(e) => {
                debug!("WASAPI mic EVENTCALLBACK rejected ({e:?}); falling back to polling");
                audio_client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    0,
                    buffer_duration_hns,
                    0,
                    mix_ptr,
                    None,
                )
            }
        };

        CoTaskMemFree(Some(mix_ptr as *const c_void));
        init_res.context("IAudioClient::Initialize(eCapture) failed")?;
        let mix_format = mix_format?;

        let capture_client: IAudioCaptureClient = audio_client
            .GetService()
            .context("IAudioClient::GetService(IAudioCaptureClient) failed for microphone")?;

        audio_client
            .Start()
            .context("IAudioClient::Start failed for microphone")?;

        let resampler = LinearResampler::new(
            mix_format.sample_rate,
            target_sample_rate,
            target_channels,
        );

        Ok(ActiveMicSession {
            audio_client,
            capture_client,
            event: event_handle,
            mix_format,
            resampler,
            started: true,
        })
    }

    unsafe fn create_polling_session(
        device: &IMMDevice,
        target_sample_rate: u32,
        target_channels: u16,
    ) -> Result<ActiveMicSession> {
        let audio_client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .context("IMMDevice::Activate(IAudioClient) failed for microphone")?;
        let mix_ptr = audio_client
            .GetMixFormat()
            .context("IAudioClient::GetMixFormat failed for microphone")?;
        if mix_ptr.is_null() {
            bail!("IAudioClient::GetMixFormat returned null for microphone");
        }
        let mix_format = parse_mix_format(mix_ptr);
        let buffer_duration_hns: i64 = 40 * TICKS_PER_MS;
        let init_res = audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            0,
            buffer_duration_hns,
            0,
            mix_ptr,
            None,
        );
        CoTaskMemFree(Some(mix_ptr as *const c_void));
        init_res.context("IAudioClient::Initialize(eCapture polling) failed")?;
        let mix_format = mix_format?;

        let capture_client: IAudioCaptureClient = audio_client
            .GetService()
            .context("IAudioClient::GetService(IAudioCaptureClient) failed for microphone")?;
        audio_client
            .Start()
            .context("IAudioClient::Start failed for microphone")?;

        let resampler = LinearResampler::new(
            mix_format.sample_rate,
            target_sample_rate,
            target_channels,
        );

        Ok(ActiveMicSession {
            audio_client,
            capture_client,
            event: None,
            mix_format,
            resampler,
            started: true,
        })
    }

    fn try_reconnect(&mut self) {
        self.session = None;
        match Self::create_session(
            self.device_id.as_deref(),
            self.target_sample_rate,
            self.target_channels,
        ) {
            Ok(session) => {
                info!(
                    "WASAPI microphone reconnected: {}Hz {}ch",
                    session.mix_format.sample_rate, session.mix_format.channels
                );
                self.session = Some(session);
            }
            Err(e) => {
                debug!("WASAPI microphone reconnect pending: {e:#}");
            }
        }
    }

    fn drain_available_packets(&mut self) -> Result<Option<PcmChunk>> {
        let session = match self.session.as_mut() {
            Some(s) => s,
            None => return Ok(None),
        };

        let mut out_samples: Vec<i16> = Vec::new();
        let target_ch = self.target_channels as usize;

        loop {
            let next_frames = unsafe { session.capture_client.GetNextPacketSize() };
            let next_frames = match next_frames {
                Ok(n) => n,
                Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                    warn!("WASAPI microphone endpoint invalidated; will reconnect");
                    self.session = None;
                    return Ok(if out_samples.is_empty() {
                        None
                    } else {
                        Some(PcmChunk {
                            capture_pts_100ns: self.clock.now_100ns(),
                            samples: out_samples,
                        })
                    });
                }
                Err(e) => {
                    return Err(e).context("Mic IAudioCaptureClient::GetNextPacketSize failed")
                }
            };

            if next_frames == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = ptr::null_mut();
            let mut num_frames: u32 = 0;
            let mut flags: u32 = 0;

            let get_res = unsafe {
                session.capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut num_frames,
                    &mut flags,
                    None,
                    None,
                )
            };

            if let Err(e) = get_res {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    warn!("WASAPI microphone endpoint invalidated during GetBuffer; will reconnect");
                    self.session = None;
                    break;
                }
                return Err(e).context("Mic IAudioCaptureClient::GetBuffer failed");
            }

            let is_silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
            let frames = num_frames as usize;

            self.f32_scratch.clear();
            if is_silent || data_ptr.is_null() {
                self.f32_scratch.resize(frames * target_ch, 0.0f32);
            } else {
                let mix = session.mix_format;
                let byte_len = frames * mix.block_align as usize;
                let raw_bytes = unsafe { std::slice::from_raw_parts(data_ptr, byte_len) };
                decode_and_remix_to_f32(
                    raw_bytes,
                    frames,
                    mix,
                    target_ch,
                    &mut self.frame_scratch,
                    &mut self.f32_scratch,
                );
            }

            unsafe {
                let _ = session.capture_client.ReleaseBuffer(num_frames);
            }

            session
                .resampler
                .process_f32_to_i16(&self.f32_scratch, &mut out_samples);
        }

        if out_samples.is_empty() {
            Ok(None)
        } else {
            Ok(Some(PcmChunk {
                capture_pts_100ns: self.clock.now_100ns(),
                samples: out_samples,
            }))
        }
    }
}

impl AudioCaptureSource for WasapiMicSource {
    fn track_id(&self) -> u8 {
        self.track_id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn sample_rate(&self) -> u32 {
        self.target_sample_rate
    }

    fn channels(&self) -> u16 {
        self.target_channels
    }

    fn read_pcm(&mut self, timeout_ms: u32) -> Result<Option<PcmChunk>> {
        if self.session.is_none() {
            std::thread::sleep(Duration::from_millis(timeout_ms.clamp(5, 50) as u64));
            self.try_reconnect();
            return Ok(None);
        }

        if let Some(chunk) = self.drain_available_packets()? {
            return Ok(Some(chunk));
        }

        let wait_ms = timeout_ms.max(1);
        let waited_on_event = if let Some(ev) = self.session.as_ref().and_then(|s| s.event.as_ref())
        {
            let res = unsafe { WaitForSingleObject(ev.0, wait_ms) };
            res == WAIT_OBJECT_0
        } else {
            std::thread::sleep(Duration::from_millis(wait_ms.min(10) as u64));
            true
        };

        if waited_on_event {
            self.drain_available_packets()
        } else {
            Ok(None)
        }
    }
}
