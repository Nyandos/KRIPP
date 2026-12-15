use crate::audio::loopback::{frames_to_100ns, AAC_FRAME_SAMPLES};
use crate::types::{AudioCodecConfig, EncodedAudioPacket};
use anyhow::{bail, Context, Result};
use log::{debug, info, warn};
use std::mem::ManuallyDrop;
use std::ptr;
use windows::core::GUID;
use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFSample, IMFTransform, MFAudioFormat_AAC, MFAudioFormat_PCM,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFShutdown,
    MFStartup, MFSTARTUP_NOSOCKET, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_USER_DATA, MF_VERSION,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

/// CLSID of Microsoft AAC Audio Encoder MFT (`CLSID_AACMFTEncoder`).
pub const CLSID_AAC_MFT_ENCODER: GUID = GUID::from_u128(0x93af0c51_2275_45d2_a35b_f2ba21caed00);

/// Size of the `HEAACWAVEINFO` trailing header placed in front of `AudioSpecificConfig`
/// inside Media Foundation's `MF_MT_USER_DATA` attribute.
const HEAACWAVEINFO_HEADER_LEN: usize = 12;

/// Snap an arbitrary requested AAC bitrate to the nearest bitrate accepted by
/// Microsoft AAC Audio Encoder MFT (96 / 128 / 160 / 192 kbps for stereo/mono).
pub fn normalize_mf_aac_bitrate_bps(requested_bps: u32) -> u32 {
    const SUPPORTED: [u32; 4] = [96_000, 128_000, 160_000, 192_000];
    *SUPPORTED
        .iter()
        .min_by_key(|&&b| b.abs_diff(requested_bps))
        .unwrap_or(&192_000)
}

/// Extract the raw MPEG-4 `AudioSpecificConfig` bytes from Media Foundation's
/// `MF_MT_USER_DATA` blob (trailing bytes after the 12-byte `HEAACWAVEINFO` fields).
pub fn extract_asc_from_mf_user_data(user_data: &[u8]) -> Option<Vec<u8>> {
    if user_data.len() > HEAACWAVEINFO_HEADER_LEN {
        Some(user_data[HEAACWAVEINFO_HEADER_LEN..].to_vec())
    } else {
        None
    }
}

/// Construct a standard 2-byte MPEG-4 `AudioSpecificConfig` for AAC-LC (objectType = 2)
/// per ISO/IEC 14496-3. Used as a fallback if `MF_MT_USER_DATA` is unavailable.
pub fn build_aac_lc_audio_specific_config(sample_rate: u32, channels: u16) -> Vec<u8> {
    let freq_index: u8 = match sample_rate {
        96_000 => 0,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        12_000 => 9,
        11_025 => 10,
        8_000 => 11,
        7_350 => 12,
        _ => 3, // default 48kHz
    };
    let object_type: u8 = 2; // AAC-LC
    let ch_cfg: u8 = (channels as u8).clamp(1, 7);
    let b0 = (object_type << 3) | (freq_index >> 1);
    let b1 = ((freq_index & 0x01) << 7) | (ch_cfg << 3);
    vec![b0, b1]
}

/// RAII guard for Media Foundation (`MFStartup` / `MFShutdown`).
struct MfGuard;

impl MfGuard {
    fn startup() -> Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
            .context("MFStartup failed for AAC encoder")?;
        Ok(Self)
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

/// Windows Media Foundation AAC-LC Encoder wrapping `Microsoft AAC Audio Encoder MFT`.
///
/// Consumes 16-bit interleaved PCM frames and emits raw AAC-LC access units
/// (no ADTS headers, `MF_MT_AAC_PAYLOAD_TYPE = 0`) plus the exact MPEG-4
/// `AudioSpecificConfig` needed by the MP4 `esds` box.
pub struct MfAacEncoder {
    _mf: MfGuard,
    mft: IMFTransform,
    track_id: u8,
    codec_config: AudioCodecConfig,
    provides_samples: bool,
    output_buffer_bytes: u32,
    default_frame_duration_100ns: i64,
    first_input_pts: Option<i64>,
    output_frames_emitted: u64,
}

impl MfAacEncoder {
    /// Create and configure a new MF AAC-LC encoder for the specified audio track.
    ///
    /// Caller must have initialized COM on the current thread before calling `new`.
    pub fn new(
        track_id: u8,
        name: String,
        sample_rate: u32,
        channels: u16,
        bitrate_bps: u32,
    ) -> Result<Self> {
        if sample_rate != 44_100 && sample_rate != 48_000 {
            bail!(
                "MF AAC encoder only supports 44100 or 48000 Hz sample rate (got {sample_rate})"
            );
        }
        if channels != 1 && channels != 2 {
            bail!("MF AAC encoder supports 1 or 2 channels in KRIPP (got {channels})");
        }

        let effective_bitrate = normalize_mf_aac_bitrate_bps(bitrate_bps);
        if effective_bitrate != bitrate_bps {
            warn!(
                "Audio bitrate {bitrate_bps} bps snapped to supported MF AAC bitrate {effective_bitrate} bps"
            );
        }

        let mf = MfGuard::startup()?;

        unsafe {
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_AAC_MFT_ENCODER, None, CLSCTX_INPROC_SERVER)
                    .context("CoCreateInstance(CLSID_AACMFTEncoder) failed")?;

            // 1. Configure Input Media Type (16-bit PCM interleaved).
            // Microsoft AAC Encoder MFT requires input type to be set BEFORE output type.
            let input_type = Self::build_pcm_input_type(sample_rate, channels)?;
            mft.SetInputType(0, &input_type, 0)
                .context("AAC MFT SetInputType(PCM) failed")?;

            // 2. Configure Output Media Type (Raw AAC-LC, payload type 0 = no ADTS headers).
            let output_type =
                Self::build_aac_output_type(sample_rate, channels, effective_bitrate)?;
            mft.SetOutputType(0, &output_type, 0)
                .context("AAC MFT SetOutputType(AAC) failed")?;

            // 3. Extract exact MPEG-4 AudioSpecificConfig from finalized output type.
            let current_out = mft
                .GetOutputCurrentType(0)
                .context("AAC MFT GetOutputCurrentType failed")?;
            let asc = Self::read_audio_specific_config(&current_out, sample_rate, channels);

            // 4. Query output stream allocation requirements.
            let out_info = mft
                .GetOutputStreamInfo(0)
                .context("AAC MFT GetOutputStreamInfo failed")?;
            let provides_samples = (out_info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                != 0;
            let output_buffer_bytes = out_info.cbSize.max(8192);

            // 5. Begin streaming.
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .context("AAC MFT BEGIN_STREAMING failed")?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .context("AAC MFT START_OF_STREAM failed")?;

            let codec_config = AudioCodecConfig {
                track_id,
                name,
                sample_rate,
                channels,
                audio_specific_config: asc,
            };

            info!(
                "MF AAC encoder initialized for track {} ({}): {}Hz {}ch {}kbps, ASC={:02x?}",
                codec_config.track_id,
                codec_config.name,
                codec_config.sample_rate,
                codec_config.channels,
                effective_bitrate / 1000,
                codec_config.audio_specific_config,
            );

            Ok(Self {
                _mf: mf,
                mft,
                track_id,
                codec_config,
                provides_samples,
                output_buffer_bytes,
                default_frame_duration_100ns: frames_to_100ns(
                    AAC_FRAME_SAMPLES as u64,
                    sample_rate,
                ),
                first_input_pts: None,
                output_frames_emitted: 0,
            })
        }
    }

    /// Return the extracted `AudioCodecConfig` (including `AudioSpecificConfig`) for the MP4 muxer.
    pub fn codec_config(&self) -> &AudioCodecConfig {
        &self.codec_config
    }

    /// Feed interleaved 16-bit PCM samples into the AAC MFT and drain all newly produced
    /// raw AAC access units.
    pub fn encode(
        &mut self,
        pcm_samples: &[i16],
        pts_100ns: i64,
        duration_100ns: i64,
    ) -> Result<Vec<EncodedAudioPacket>> {
        if pcm_samples.is_empty() {
            return Ok(Vec::new());
        }
        if self.first_input_pts.is_none() {
            self.first_input_pts = Some(pts_100ns);
        }

        let sample = unsafe { self.create_pcm_sample(pcm_samples, pts_100ns, duration_100ns)? };
        let mut packets = Vec::new();

        unsafe {
            match self.mft.ProcessInput(0, &sample, 0) {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    // Output queue is full: drain first, then retry ProcessInput once.
                    self.drain_outputs(&mut packets)?;
                    self.mft
                        .ProcessInput(0, &sample, 0)
                        .context("AAC MFT ProcessInput retry failed after drain")?;
                }
                Err(e) => return Err(e).context("AAC MFT ProcessInput failed"),
            }
        }

        self.drain_outputs(&mut packets)?;
        Ok(packets)
    }

    /// Signal end-of-stream and drain any buffered trailing AAC frames from the encoder.
    pub fn flush(&mut self) -> Result<Vec<EncodedAudioPacket>> {
        let mut packets = Vec::new();
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        self.drain_outputs(&mut packets)?;
        Ok(packets)
    }

    unsafe fn build_pcm_input_type(sample_rate: u32, channels: u16) -> Result<IMFMediaType> {
        let mt = MFCreateMediaType().context("MFCreateMediaType(input) failed")?;
        let block_align = (channels as u32) * 2;
        let avg_bytes_per_sec = sample_rate * block_align;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
        mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
        mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels as u32)?;
        mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align)?;
        mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes_per_sec)?;
        Ok(mt)
    }

    unsafe fn build_aac_output_type(
        sample_rate: u32,
        channels: u16,
        bitrate_bps: u32,
    ) -> Result<IMFMediaType> {
        let mt = MFCreateMediaType().context("MFCreateMediaType(output) failed")?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
        mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
        mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels as u32)?;
        mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bitrate_bps / 8)?;
        // 0 = raw AAC access units (no ADTS/LOAS headers), required for MP4 mdat.
        mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
        // 0x29 = AAC-LC Level 2.
        mt.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
        Ok(mt)
    }

    unsafe fn read_audio_specific_config(
        output_type: &IMFMediaType,
        sample_rate: u32,
        channels: u16,
    ) -> Vec<u8> {
        if let Ok(blob_len) = output_type.GetBlobSize(&MF_MT_USER_DATA) {
            if blob_len > 0 {
                let mut buf = vec![0u8; blob_len as usize];
                let mut copied = 0u32;
                if output_type
                    .GetBlob(&MF_MT_USER_DATA, &mut buf, Some(&mut copied))
                    .is_ok()
                {
                    let slice = &buf[..(copied as usize).min(buf.len())];
                    if let Some(asc) = extract_asc_from_mf_user_data(slice) {
                        debug!(
                            "Extracted {}-byte AudioSpecificConfig from MF_MT_USER_DATA ({} total bytes): {:02x?}",
                            asc.len(),
                            slice.len(),
                            asc
                        );
                        return asc;
                    }
                }
            }
        }
        let fallback = build_aac_lc_audio_specific_config(sample_rate, channels);
        warn!(
            "MF_MT_USER_DATA did not contain AudioSpecificConfig; using synthesized AAC-LC ASC {:02x?}",
            fallback
        );
        fallback
    }

    unsafe fn create_pcm_sample(
        &self,
        pcm_samples: &[i16],
        pts_100ns: i64,
        duration_100ns: i64,
    ) -> Result<IMFSample> {
        let byte_len = pcm_samples.len() * std::mem::size_of::<i16>();
        let buffer = MFCreateMemoryBuffer(byte_len as u32)
            .context("MFCreateMemoryBuffer(PCM) failed")?;

        let mut dst_ptr: *mut u8 = ptr::null_mut();
        buffer
            .Lock(&mut dst_ptr, None, None)
            .context("IMFMediaBuffer::Lock(PCM) failed")?;
        ptr::copy_nonoverlapping(pcm_samples.as_ptr() as *const u8, dst_ptr, byte_len);
        buffer
            .Unlock()
            .context("IMFMediaBuffer::Unlock(PCM) failed")?;
        buffer
            .SetCurrentLength(byte_len as u32)
            .context("IMFMediaBuffer::SetCurrentLength(PCM) failed")?;

        let sample = MFCreateSample().context("MFCreateSample(PCM) failed")?;
        sample
            .AddBuffer(&buffer)
            .context("IMFSample::AddBuffer(PCM) failed")?;
        sample
            .SetSampleTime(pts_100ns)
            .context("IMFSample::SetSampleTime(PCM) failed")?;
        sample
            .SetSampleDuration(duration_100ns)
            .context("IMFSample::SetSampleDuration(PCM) failed")?;
        Ok(sample)
    }

    unsafe fn allocate_output_sample(&self) -> Result<IMFSample> {
        let buffer = MFCreateMemoryBuffer(self.output_buffer_bytes)
            .context("MFCreateMemoryBuffer(AAC out) failed")?;
        let sample = MFCreateSample().context("MFCreateSample(AAC out) failed")?;
        sample
            .AddBuffer(&buffer)
            .context("IMFSample::AddBuffer(AAC out) failed")?;
        Ok(sample)
    }

    fn drain_outputs(&mut self, out: &mut Vec<EncodedAudioPacket>) -> Result<()> {
        loop {
            unsafe {
                let prealloc_sample = if self.provides_samples {
                    None
                } else {
                    Some(self.allocate_output_sample()?)
                };

                let mut output_buffers = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(prealloc_sample),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status: u32 = 0;

                let res = self.mft.ProcessOutput(0, &mut output_buffers, &mut status);

                // Always take ownership back from ManuallyDrop so COM refs never leak.
                let out_sample = ManuallyDrop::take(&mut output_buffers[0].pSample);
                let _out_events = ManuallyDrop::take(&mut output_buffers[0].pEvents);

                match res {
                    Ok(()) => {
                        if let Some(sample) = out_sample {
                            if let Some(packet) = self.extract_packet(&sample)? {
                                out.push(packet);
                            }
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        break;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        if let Ok(new_out) = self.mft.GetOutputCurrentType(0) {
                            let asc = Self::read_audio_specific_config(
                                &new_out,
                                self.codec_config.sample_rate,
                                self.codec_config.channels,
                            );
                            self.codec_config.audio_specific_config = asc;
                        }
                        if let Ok(info) = self.mft.GetOutputStreamInfo(0) {
                            self.output_buffer_bytes = info.cbSize.max(8192);
                        }
                        continue;
                    }
                    Err(e) => return Err(e).context("AAC MFT ProcessOutput failed"),
                }
            }
        }
        Ok(())
    }

    unsafe fn extract_packet(&mut self, sample: &IMFSample) -> Result<Option<EncodedAudioPacket>> {
        let buffer = sample
            .ConvertToContiguousBuffer()
            .context("IMFSample::ConvertToContiguousBuffer(AAC) failed")?;

        let mut data_ptr: *mut u8 = ptr::null_mut();
        let mut current_len: u32 = 0;
        buffer
            .Lock(&mut data_ptr, None, Some(&mut current_len))
            .context("IMFMediaBuffer::Lock(AAC) failed")?;

        let data = if current_len > 0 && !data_ptr.is_null() {
            std::slice::from_raw_parts(data_ptr, current_len as usize).to_vec()
        } else {
            Vec::new()
        };

        let _ = buffer.Unlock();

        if data.is_empty() {
            return Ok(None);
        }

        let fallback_pts = self.first_input_pts.unwrap_or(0)
            + frames_to_100ns(
                self.output_frames_emitted * AAC_FRAME_SAMPLES as u64,
                self.codec_config.sample_rate,
            );
        let pts_100ns = sample.GetSampleTime().unwrap_or(fallback_pts);
        let raw_dur = sample.GetSampleDuration().unwrap_or(0);
        let duration_100ns = if raw_dur > 0 {
            raw_dur
        } else {
            self.default_frame_duration_100ns
        };
        self.output_frames_emitted += 1;

        Ok(Some(EncodedAudioPacket {
            track_id: self.track_id,
            pts_100ns,
            duration_100ns,
            data,
        }))
    }
}
