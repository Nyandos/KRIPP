use crate::types::{MediaClock, TICKS_PER_MS, TICKS_PER_SEC};
use anyhow::{bail, Context, Result};
use log::{debug, info, warn};
use std::ffi::c_void;
use std::ptr;
use std::time::Duration;
use windows::core::GUID;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

/// Number of PCM frames per AAC-LC access unit.
pub const AAC_FRAME_SAMPLES: usize = 1024;

/// A chunk of interleaved 16-bit signed PCM audio at the pipeline's target format.
#[derive(Debug, Clone)]
pub struct PcmChunk {
    /// Capture wall-clock timestamp (in 100ns ticks from the shared `MediaClock`)
    /// corresponding to the end of this chunk.
    pub capture_pts_100ns: i64,
    /// Interleaved 16-bit signed PCM samples (`frames * channels`).
    pub samples: Vec<i16>,
}

/// Extensible abstraction for any audio capture source (Desktop WASAPI loopback,
/// future microphone input, or future per-process WASAPI loopback).
///
/// Every source is tagged with a logical `track_id` and human-readable `name` so
/// multi-track capture plugs straight into the encoder and replay buffer pipeline.
pub trait AudioCaptureSource: Send {
    fn track_id(&self) -> u8;
    fn name(&self) -> &str;
    fn sample_rate(&self) -> u32;
    fn channels(&self) -> u16;

    /// Pull available PCM audio already converted to 16-bit interleaved PCM at
    /// `self.sample_rate()` and `self.channels()`.
    ///
    /// Returns `Ok(None)` when no packets are available within `timeout_ms`
    /// (for example during system silence on WASAPI loopback).
    fn read_pcm(&mut self, timeout_ms: u32) -> Result<Option<PcmChunk>>;
}

/// Convert a single IEEE 32-bit float audio sample in `[-1.0, 1.0]` to 16-bit signed PCM.
#[inline]
pub fn float32_to_i16(sample: f32) -> i16 {
    if !sample.is_finite() {
        return 0;
    }
    let clamped = sample.clamp(-1.0, 1.0);
    if clamped >= 0.0 {
        (clamped * 32767.0).round() as i16
    } else {
        (clamped * 32768.0).round() as i16
    }
}

/// Convert a slice of interleaved IEEE float32 samples into 16-bit signed PCM.
pub fn convert_f32_slice_to_i16(input: &[f32], out: &mut Vec<i16>) {
    out.reserve(input.len());
    for &s in input {
        out.push(float32_to_i16(s));
    }
}

/// Downmix/upmix a single multi-channel float32 frame to the requested output channel count.
#[inline]
fn remix_frame_to_f32(src_frame: &[f32], dst_channels: usize, out: &mut Vec<f32>) {
    let src_ch = src_frame.len();
    match (src_ch, dst_channels) {
        (s, d) if s == d => {
            out.extend_from_slice(src_frame);
        }
        (1, 2) => {
            let v = src_frame[0];
            out.push(v);
            out.push(v);
        }
        (_, 1) => {
            let sum: f32 = src_frame.iter().copied().sum();
            out.push((sum / src_ch.max(1) as f32).clamp(-1.0, 1.0));
        }
        (s, 2) if s >= 6 => {
            // Standard 5.1 / 7.1 layout: FL(0), FR(1), FC(2), LFE(3), BL(4), BR(5), [SL(6), SR(7)]
            let fl = src_frame[0];
            let fr = src_frame[1];
            let fc = src_frame[2];
            let bl = src_frame[4];
            let br = src_frame[5];
            let (sl, sr) = if s >= 8 {
                (src_frame[6], src_frame[7])
            } else {
                (0.0, 0.0)
            };
            let c = 0.707_106_77_f32;
            let l = (fl + c * fc + c * bl + c * sl).clamp(-1.0, 1.0);
            let r = (fr + c * fc + c * br + c * sr).clamp(-1.0, 1.0);
            out.push(l);
            out.push(r);
        }
        (s, 2) => {
            // Generic >2 channel downmix (e.g. 3 or 4 channels)
            let fl = src_frame[0];
            let fr = src_frame[1];
            let extra: f32 = src_frame[2..].iter().copied().sum::<f32>() / (s - 2) as f32;
            let c = 0.5_f32;
            out.push((fl + c * extra).clamp(-1.0, 1.0));
            out.push((fr + c * extra).clamp(-1.0, 1.0));
        }
        (_, d) => {
            for ch in 0..d {
                out.push(src_frame[ch % src_ch.max(1)]);
            }
        }
    }
}

/// Stateful streaming linear resampler preserving fractional sample phase across
/// chunk boundaries so sample-rate conversion (e.g., 44.1kHz -> 48kHz) has no clicks.
#[derive(Debug, Clone)]
pub struct LinearResampler {
    src_rate: u32,
    dst_rate: u32,
    channels: usize,
    step: f64,
    phase: f64,
    prev_frame: Vec<f32>,
    has_prev: bool,
}

impl LinearResampler {
    pub fn new(src_rate: u32, dst_rate: u32, channels: u16) -> Self {
        let ch = channels.max(1) as usize;
        let step = src_rate as f64 / dst_rate.max(1) as f64;
        Self {
            src_rate,
            dst_rate,
            channels: ch,
            step,
            phase: 0.0,
            prev_frame: vec![0.0; ch],
            has_prev: false,
        }
    }

    pub fn is_passthrough(&self) -> bool {
        self.src_rate == self.dst_rate
    }

    /// Resample interleaved float32 frames and append 16-bit PCM samples to `out`.
    pub fn process_f32_to_i16(&mut self, input_f32: &[f32], out: &mut Vec<i16>) {
        if input_f32.is_empty() {
            return;
        }
        if self.is_passthrough() {
            convert_f32_slice_to_i16(input_f32, out);
            return;
        }

        let ch = self.channels;
        let in_frames = input_f32.len() / ch;
        if in_frames == 0 {
            return;
        }

        // Fast estimate for reservation
        let est_out_frames = ((in_frames as f64) / self.step).ceil() as usize + 2;
        out.reserve(est_out_frames * ch);

        if !self.has_prev {
            self.prev_frame.copy_from_slice(&input_f32[..ch]);
            self.has_prev = true;
            self.phase = 0.0;
        }

        // Virtual stream layout for this call:
        // index -1 => self.prev_frame
        // index 0 .. in_frames - 1 => input_f32[idx*ch .. (idx+1)*ch]
        // We keep phase in [-1.0, in_frames - 1.0).
        while self.phase < (in_frames as f64 - 1.0) {
            let idx_floor = self.phase.floor() as isize;
            let frac = (self.phase - idx_floor as f64) as f32;
            let idx_next = idx_floor + 1;

            let f0 = if idx_floor < 0 {
                &self.prev_frame[..]
            } else {
                let i = idx_floor as usize;
                &input_f32[i * ch..(i + 1) * ch]
            };
            let f1 = if idx_next < 0 {
                &self.prev_frame[..]
            } else {
                let i = (idx_next as usize).min(in_frames - 1);
                &input_f32[i * ch..(i + 1) * ch]
            };

            for c in 0..ch {
                let val = f0[c] + (f1[c] - f0[c]) * frac;
                out.push(float32_to_i16(val));
            }
            self.phase += self.step;
        }

        // Shift phase so the last frame of this chunk becomes index -1 on the next call.
        self.phase -= in_frames as f64;
        let last_start = (in_frames - 1) * ch;
        self.prev_frame
            .copy_from_slice(&input_f32[last_start..last_start + ch]);
    }
}

/// Converts raw frame counts to 100-nanosecond ticks.
#[inline]
pub fn frames_to_100ns(frames: u64, sample_rate: u32) -> i64 {
    ((frames as i128 * TICKS_PER_SEC as i128) / sample_rate.max(1) as i128) as i64
}

/// Converts 100-nanosecond ticks to whole PCM frames.
#[inline]
pub fn ticks_100ns_to_frames(ticks: i64, sample_rate: u32) -> usize {
    if ticks <= 0 {
        return 0;
    }
    ((ticks as i128 * sample_rate as i128) / TICKS_PER_SEC as i128) as usize
}

/// A fixed-size PCM block ready to feed into the AAC encoder, stamped with exact
/// monotonic 100ns PTS derived from the shared `MediaClock`.
#[derive(Debug, Clone)]
pub struct PcmFrameBlock {
    pub pts_100ns: i64,
    pub duration_100ns: i64,
    pub samples: Vec<i16>,
}

/// Silence-injecting, drift-correcting PCM framer aligned to the shared monotonic clock.
///
/// Handles the critical Windows WASAPI loopback edge case: when the system is silent,
/// WASAPI emits ZERO packets. `SilenceAlignedFramer` monitors wall-clock elapsed time
/// against emitted PCM frame count and injects silent PCM blocks cleanly so audio and
/// video timestamps stay tightly synchronized in the MP4 with zero drift.
#[derive(Debug)]
pub struct SilenceAlignedFramer {
    sample_rate: u32,
    channels: usize,
    block_frames: usize,
    origin_pts_100ns: i64,
    /// Total PCM frames accepted into the timeline so far (used for drift measurement).
    timeline_frames: u64,
    /// Total PCM frames emitted in complete `PcmFrameBlock`s so far (used for exact block PTS).
    emitted_frames: u64,
    /// Pending interleaved `i16` samples waiting to form a complete `block_frames` block.
    pending: Vec<i16>,
    /// Jitter tolerance before injecting silence or trimming during live audio.
    drift_deadband_100ns: i64,
    /// Safety cushion kept behind wall-clock when synthesizing silence during idle periods.
    silence_cushion_100ns: i64,
}

impl SilenceAlignedFramer {
    pub fn new(sample_rate: u32, channels: u16, origin_pts_100ns: i64) -> Self {
        Self::with_block_frames(sample_rate, channels, origin_pts_100ns, AAC_FRAME_SAMPLES)
    }

    pub fn with_block_frames(
        sample_rate: u32,
        channels: u16,
        origin_pts_100ns: i64,
        block_frames: usize,
    ) -> Self {
        let ch = channels.max(1) as usize;
        Self {
            sample_rate,
            channels: ch,
            block_frames,
            origin_pts_100ns,
            timeline_frames: 0,
            emitted_frames: 0,
            pending: Vec::with_capacity(block_frames * ch * 2),
            drift_deadband_100ns: 45 * TICKS_PER_MS,
            silence_cushion_100ns: 20 * TICKS_PER_MS,
        }
    }

    /// Current timeline timestamp (end of all queued + emitted audio) in 100ns ticks.
    #[inline]
    pub fn timeline_pts_100ns(&self) -> i64 {
        self.origin_pts_100ns + frames_to_100ns(self.timeline_frames, self.sample_rate)
    }

    /// Ingest a live PCM chunk captured at `chunk.capture_pts_100ns`, correcting for
    /// any preceding silence gap or clock drift, and return all complete fixed-size blocks.
    pub fn push_live_chunk(&mut self, chunk: &PcmChunk) -> Vec<PcmFrameBlock> {
        let frame_count = chunk.samples.len() / self.channels;
        if frame_count == 0 {
            return self.poll_silence(chunk.capture_pts_100ns);
        }

        let chunk_dur = frames_to_100ns(frame_count as u64, self.sample_rate);
        let projected_end = self.timeline_pts_100ns() + chunk_dur;
        let drift = chunk.capture_pts_100ns - projected_end;

        if drift > self.drift_deadband_100ns {
            // Audio timeline is behind wall clock (e.g. after a silence gap): pad with silence.
            let gap_frames = ticks_100ns_to_frames(drift, self.sample_rate);
            if gap_frames > 0 {
                self.push_silence_frames(gap_frames);
            }
            self.push_raw_samples(&chunk.samples[..frame_count * self.channels]);
        } else if drift < -self.drift_deadband_100ns {
            // Audio timeline is significantly ahead of wall clock: trim leading frames.
            let excess_frames = ticks_100ns_to_frames(-drift, self.sample_rate);
            if excess_frames < frame_count {
                let keep_start = excess_frames * self.channels;
                self.push_raw_samples(&chunk.samples[keep_start..frame_count * self.channels]);
            }
        } else {
            // Within normal WASAPI scheduling jitter: append continuously with zero glitches.
            self.push_raw_samples(&chunk.samples[..frame_count * self.channels]);
        }

        self.drain_complete_blocks()
    }

    /// Called when WASAPI emitted no packets (system silence). If wall clock has moved
    /// sufficiently ahead of the audio timeline, synthesizes silent PCM blocks aligned
    /// to `now_100ns` while preserving a small cushion for seamless resumption.
    pub fn poll_silence(&mut self, now_100ns: i64) -> Vec<PcmFrameBlock> {
        let target_pts = now_100ns - self.silence_cushion_100ns;
        let block_dur = frames_to_100ns(self.block_frames as u64, self.sample_rate);
        let lag = target_pts - self.timeline_pts_100ns();

        if lag >= block_dur {
            let needed_frames = ticks_100ns_to_frames(lag, self.sample_rate);
            if needed_frames > 0 {
                self.push_silence_frames(needed_frames);
            }
        }

        self.drain_complete_blocks()
    }

    /// Flush any partial trailing samples padded with zeros on clean shutdown.
    pub fn flush(&mut self) -> Vec<PcmFrameBlock> {
        let pending_frames = self.pending.len() / self.channels;
        if pending_frames > 0 && pending_frames < self.block_frames {
            let pad_frames = self.block_frames - pending_frames;
            self.push_silence_frames(pad_frames);
        }
        self.drain_complete_blocks()
    }

    fn push_raw_samples(&mut self, samples: &[i16]) {
        let frames = samples.len() / self.channels;
        self.pending.extend_from_slice(&samples[..frames * self.channels]);
        self.timeline_frames += frames as u64;
    }

    fn push_silence_frames(&mut self, frames: usize) {
        let new_len = self.pending.len() + frames * self.channels;
        self.pending.resize(new_len, 0i16);
        self.timeline_frames += frames as u64;
    }

    fn drain_complete_blocks(&mut self) -> Vec<PcmFrameBlock> {
        let block_samples = self.block_frames * self.channels;
        let num_blocks = self.pending.len() / block_samples;
        if num_blocks == 0 {
            return Vec::new();
        }

        let mut blocks = Vec::with_capacity(num_blocks);
        for _ in 0..num_blocks {
            let pts_100ns =
                self.origin_pts_100ns + frames_to_100ns(self.emitted_frames, self.sample_rate);
            let next_emitted = self.emitted_frames + self.block_frames as u64;
            let next_pts =
                self.origin_pts_100ns + frames_to_100ns(next_emitted, self.sample_rate);
            let duration_100ns = (next_pts - pts_100ns).max(1);
            let samples: Vec<i16> = self.pending.drain(..block_samples).collect();
            self.emitted_frames = next_emitted;
            blocks.push(PcmFrameBlock {
                pts_100ns,
                duration_100ns,
                samples,
            });
        }
        blocks
    }
}

/// Supported WASAPI input sample formats decoded from `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SampleEncoding {
    Float32,
    Pcm16,
    Pcm24,
    Pcm32,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct MixFormatInfo {
    pub(crate) sample_rate: u32,
    pub(crate) channels: u16,
    pub(crate) block_align: u16,
    pub(crate) encoding: SampleEncoding,
}

/// RAII wrapper for a Win32 event handle.
pub(crate) struct EventHandle(pub(crate) HANDLE);

impl EventHandle {
    pub(crate) fn new_auto_reset() -> Result<Self> {
        let handle = unsafe { CreateEventW(None, false, false, None) }
            .context("CreateEventW failed for WASAPI")?;
        Ok(Self(handle))
    }
}

impl Drop for EventHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

// EventHandle wraps an OS kernel event handle owned solely by the capture source thread.
unsafe impl Send for EventHandle {}

struct ActiveWasapiSession {
    audio_client: IAudioClient,
    capture_client: IAudioCaptureClient,
    event: Option<EventHandle>,
    mix_format: MixFormatInfo,
    resampler: LinearResampler,
    started: bool,
}

impl Drop for ActiveWasapiSession {
    fn drop(&mut self) {
        if self.started {
            unsafe {
                let _ = self.audio_client.Stop();
            }
        }
    }
}

/// Windows WASAPI Loopback capture source (`IMMDeviceEnumerator` -> default `eRender`
/// endpoint -> `AUDCLNT_STREAMFLAGS_LOOPBACK`).
///
/// Supports event-driven capture with automatic fallback to low-overhead polling,
/// transparent format conversion (Float32 / PCM16 / PCM24 / PCM32, mono / stereo /
/// 5.1 / 7.1), streaming resampling to the target sample rate, and automatic
/// recovery if the user changes their default Windows audio output device.
pub struct WasapiLoopbackSource {
    track_id: u8,
    name: String,
    target_sample_rate: u32,
    target_channels: u16,
    clock: MediaClock,
    session: Option<ActiveWasapiSession>,
    /// Reusable scratch buffer for float32 remixed frames (avoids per-packet heap churn).
    f32_scratch: Vec<f32>,
    /// Reusable scratch buffer for one decoded input frame before channel remixing.
    frame_scratch: Vec<f32>,
}

// COM objects in WasapiLoopbackSource are created and used on the dedicated MTA audio thread.
unsafe impl Send for WasapiLoopbackSource {}

impl WasapiLoopbackSource {
    /// Open the default Windows render endpoint in WASAPI loopback mode.
    ///
    /// Caller must have initialized COM (`CoInitializeEx(..., COINIT_MULTITHREADED)`)
    /// on the current thread.
    pub fn open_default(
        track_id: u8,
        name: String,
        target_sample_rate: u32,
        target_channels: u16,
        clock: MediaClock,
    ) -> Result<Self> {
        let session = Self::create_session(target_sample_rate, target_channels)?;
        info!(
            "WASAPI loopback opened for track {} ({}): device={}Hz {}ch {:?} -> target={}Hz {}ch (event_driven={})",
            track_id,
            name,
            session.mix_format.sample_rate,
            session.mix_format.channels,
            session.mix_format.encoding,
            target_sample_rate,
            target_channels,
            session.event.is_some(),
        );
        Ok(Self {
            track_id,
            name,
            target_sample_rate,
            target_channels,
            clock,
            session: Some(session),
            f32_scratch: Vec::with_capacity(4096),
            frame_scratch: Vec::with_capacity(8),
        })
    }

    fn create_session(
        target_sample_rate: u32,
        target_channels: u16,
    ) -> Result<ActiveWasapiSession> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .context("CoCreateInstance(MMDeviceEnumerator) failed")?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .context("GetDefaultAudioEndpoint(eRender, eConsole) failed")?;
            let audio_client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .context("IMMDevice::Activate(IAudioClient) failed")?;

            let mix_ptr = audio_client
                .GetMixFormat()
                .context("IAudioClient::GetMixFormat failed")?;
            if mix_ptr.is_null() {
                bail!("IAudioClient::GetMixFormat returned null");
            }
            let mix_format = parse_mix_format(mix_ptr);

            // Request a 40ms shared-mode buffer (400,000 100ns ticks).
            let buffer_duration_hns: i64 = 40 * TICKS_PER_MS;

            // Try event-driven loopback first (supported on Win10 1703+ / Win11),
            // falling back to low-overhead polling if the driver rejects EVENTCALLBACK.
            let mut event_handle: Option<EventHandle> = None;
            let event_init = audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                buffer_duration_hns,
                0,
                mix_ptr,
                None,
            );

            let init_res = match event_init {
                Ok(()) => {
                    let ev = EventHandle::new_auto_reset()?;
                    if let Err(e) = audio_client.SetEventHandle(ev.0) {
                        warn!("IAudioClient::SetEventHandle failed ({e:?}); retrying polling mode");
                        // Need a fresh IAudioClient to re-initialize without EVENTCALLBACK.
                        CoTaskMemFree(Some(mix_ptr as *const c_void));
                        return Self::create_polling_session(
                            &device,
                            target_sample_rate,
                            target_channels,
                        );
                    }
                    event_handle = Some(ev);
                    Ok(())
                }
                Err(e) => {
                    debug!(
                        "WASAPI loopback EVENTCALLBACK rejected ({e:?}); falling back to polling"
                    );
                    audio_client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_LOOPBACK,
                        buffer_duration_hns,
                        0,
                        mix_ptr,
                        None,
                    )
                }
            };

            CoTaskMemFree(Some(mix_ptr as *const c_void));
            init_res.context("IAudioClient::Initialize(LOOPBACK) failed")?;
            let mix_format = mix_format?;

            let capture_client: IAudioCaptureClient = audio_client
                .GetService()
                .context("IAudioClient::GetService(IAudioCaptureClient) failed")?;

            audio_client
                .Start()
                .context("IAudioClient::Start failed")?;

            let resampler = LinearResampler::new(
                mix_format.sample_rate,
                target_sample_rate,
                target_channels,
            );

            Ok(ActiveWasapiSession {
                audio_client,
                capture_client,
                event: event_handle,
                mix_format,
                resampler,
                started: true,
            })
        }
    }

    unsafe fn create_polling_session(
        device: &windows::Win32::Media::Audio::IMMDevice,
        target_sample_rate: u32,
        target_channels: u16,
    ) -> Result<ActiveWasapiSession> {
        let audio_client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .context("IMMDevice::Activate(IAudioClient) failed")?;
        let mix_ptr = audio_client
            .GetMixFormat()
            .context("IAudioClient::GetMixFormat failed")?;
        if mix_ptr.is_null() {
            bail!("IAudioClient::GetMixFormat returned null");
        }
        let mix_format = parse_mix_format(mix_ptr);
        let buffer_duration_hns: i64 = 40 * TICKS_PER_MS;
        let init_res = audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            buffer_duration_hns,
            0,
            mix_ptr,
            None,
        );
        CoTaskMemFree(Some(mix_ptr as *const c_void));
        init_res.context("IAudioClient::Initialize(LOOPBACK polling) failed")?;
        let mix_format = mix_format?;

        let capture_client: IAudioCaptureClient = audio_client
            .GetService()
            .context("IAudioClient::GetService(IAudioCaptureClient) failed")?;
        audio_client
            .Start()
            .context("IAudioClient::Start failed")?;

        let resampler = LinearResampler::new(
            mix_format.sample_rate,
            target_sample_rate,
            target_channels,
        );

        Ok(ActiveWasapiSession {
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
        match Self::create_session(self.target_sample_rate, self.target_channels) {
            Ok(session) => {
                info!(
                    "WASAPI loopback reconnected for track {} ({}): {}Hz {}ch",
                    self.track_id,
                    self.name,
                    session.mix_format.sample_rate,
                    session.mix_format.channels
                );
                self.session = Some(session);
            }
            Err(e) => {
                debug!("WASAPI loopback reconnect pending: {e:#}");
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
                    warn!("WASAPI audio endpoint invalidated; will reconnect");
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
                Err(e) => return Err(e).context("IAudioCaptureClient::GetNextPacketSize failed"),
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
                    warn!("WASAPI audio endpoint invalidated during GetBuffer; will reconnect");
                    self.session = None;
                    break;
                }
                return Err(e).context("IAudioCaptureClient::GetBuffer failed");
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

impl AudioCaptureSource for WasapiLoopbackSource {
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

        // First drain anything already queued so we never sleep unnecessarily.
        if let Some(chunk) = self.drain_available_packets()? {
            return Ok(Some(chunk));
        }

        // Wait for the next WASAPI packet (or timeout during silence).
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

pub(crate) unsafe fn parse_mix_format(ptr: *const WAVEFORMATEX) -> Result<MixFormatInfo> {
    let wf = ptr::read_unaligned(ptr);
    let sample_rate = wf.nSamplesPerSec;
    let channels = wf.nChannels;
    let bits = wf.wBitsPerSample;
    let block_align = wf.nBlockAlign;
    let format_tag = wf.wFormatTag as u32;

    let encoding = if format_tag == WAVE_FORMAT_IEEE_FLOAT {
        SampleEncoding::Float32
    } else if format_tag == WAVE_FORMAT_PCM {
        pcm_encoding_from_bits(bits)?
    } else if format_tag == WAVE_FORMAT_EXTENSIBLE {
        let ext = ptr::read_unaligned(ptr as *const WAVEFORMATEXTENSIBLE);
        let sub_format: GUID = ext.SubFormat;
        if sub_format == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            SampleEncoding::Float32
        } else if sub_format == KSDATAFORMAT_SUBTYPE_PCM {
            pcm_encoding_from_bits(bits)?
        } else {
            bail!(
                "unsupported WAVEFORMATEXTENSIBLE SubFormat GUID: {:?}",
                sub_format
            );
        }
    } else {
        bail!(
            "unsupported WASAPI mix format tag: 0x{:04x} ({} bits)",
            format_tag,
            bits
        );
    };

    Ok(MixFormatInfo {
        sample_rate,
        channels,
        block_align,
        encoding,
    })
}

fn pcm_encoding_from_bits(bits: u16) -> Result<SampleEncoding> {
    match bits {
        16 => Ok(SampleEncoding::Pcm16),
        24 => Ok(SampleEncoding::Pcm24),
        32 => Ok(SampleEncoding::Pcm32),
        other => bail!("unsupported PCM bit depth: {other}"),
    }
}

pub(crate) fn decode_and_remix_to_f32(
    raw: &[u8],
    frames: usize,
    mix: MixFormatInfo,
    target_channels: usize,
    frame_scratch: &mut Vec<f32>,
    out_f32: &mut Vec<f32>,
) {
    let src_ch = mix.channels as usize;
    let frame_bytes = mix.block_align as usize;
    out_f32.reserve(frames * target_channels);

    // Fast path: Float32 with matching channel count (by far the most common on Windows: 48kHz stereo f32).
    if mix.encoding == SampleEncoding::Float32 && src_ch == target_channels && frame_bytes == src_ch * 4 {
        for chunk in raw[..frames * frame_bytes].chunks_exact(4) {
            let s = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            out_f32.push(s);
        }
        return;
    }

    frame_scratch.resize(src_ch, 0.0);
    for f in 0..frames {
        let base = f * frame_bytes;
        let frame_slice = &raw[base..base + frame_bytes];
        match mix.encoding {
            SampleEncoding::Float32 => {
                for c in 0..src_ch {
                    let o = c * 4;
                    frame_scratch[c] = f32::from_le_bytes([
                        frame_slice[o],
                        frame_slice[o + 1],
                        frame_slice[o + 2],
                        frame_slice[o + 3],
                    ]);
                }
            }
            SampleEncoding::Pcm16 => {
                for c in 0..src_ch {
                    let o = c * 2;
                    let v = i16::from_le_bytes([frame_slice[o], frame_slice[o + 1]]);
                    frame_scratch[c] = v as f32 / 32768.0;
                }
            }
            SampleEncoding::Pcm24 => {
                for c in 0..src_ch {
                    let o = c * 3;
                    let b0 = frame_slice[o] as i32;
                    let b1 = (frame_slice[o + 1] as i32) << 8;
                    let b2 = (frame_slice[o + 2] as i8 as i32) << 16;
                    let v = b0 | b1 | b2;
                    frame_scratch[c] = v as f32 / 8_388_608.0;
                }
            }
            SampleEncoding::Pcm32 => {
                for c in 0..src_ch {
                    let o = c * 4;
                    let v = i32::from_le_bytes([
                        frame_slice[o],
                        frame_slice[o + 1],
                        frame_slice[o + 2],
                        frame_slice[o + 3],
                    ]);
                    frame_scratch[c] = v as f32 / 2_147_483_648.0;
                }
            }
        }
        remix_frame_to_f32(frame_scratch, target_channels, out_f32);
    }
}
