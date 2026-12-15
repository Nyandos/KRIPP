use crate::config::VideoConfig;
use crate::types::{EncodedVideoPacket, VideoCodecConfig, TICKS_PER_SEC};
use anyhow::{anyhow, Context, Result};
use std::mem::ManuallyDrop;
use std::ptr;
use std::time::{Duration, Instant};
use windows::core::{Interface, GUID, VARIANT};
use windows::Win32::Foundation::{E_NOTIMPL, RECT};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_High, eAVEncH264VProfile_Main,
    CLSID_MSH264EncoderMFT, ICodecAPI, IMF2DBuffer, IMFActivate, IMFDXGIDeviceManager,
    IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFShutdown, MFStartup, MFTEnumEx, MFMediaType_Video, MFNominalRange_16_235,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFVideoPrimaries_BT709,
    MFVideoTransFunc_709, MFVideoTransferMatrix_BT709, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncH264CABACEnable,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, METransformDrainComplete,
    METransformHaveOutput, METransformNeedInput, MFSampleExtension_CleanPoint, MFSTARTUP_NOSOCKET,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MF_EVENT_FLAG_NO_WAIT, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX,
    MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};

/// Parsed metadata from an H.264 Annex-B access unit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct H264AccessUnitInfo {
    /// Raw SPS NAL unit bytes (without Annex-B start code), if present.
    pub sps: Option<Vec<u8>>,
    /// Raw PPS NAL unit bytes (without Annex-B start code), if present.
    pub pps: Option<Vec<u8>>,
    /// True if the access unit contains an IDR slice (NAL unit type 5).
    pub is_keyframe: bool,
    /// True if the access unit contains any VCL slice (NAL unit types 1..=5).
    pub has_vcl_slice: bool,
}

/// Scans an H.264 Annex-B byte stream (`00 00 01` or `00 00 00 01` start codes)
/// and returns slices of each raw NAL unit (without the start code prefix).
pub fn parse_annex_b_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut nalus = Vec::new();
    let len = data.len();
    let mut i = 0;

    // Find start code offsets: (start_code_pos, payload_start_pos)
    let mut starts: Vec<(usize, usize)> = Vec::new();
    while i + 3 <= len {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 4 <= len && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    for idx in 0..starts.len() {
        let payload_start = starts[idx].1;
        let payload_end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            len
        };
        if payload_start < payload_end {
            // Trim trailing zero padding bytes that may sit immediately before a 3-byte start code.
            let mut end = payload_end;
            while end > payload_start && data[end - 1] == 0 && idx + 1 < starts.len() {
                end -= 1;
            }
            if payload_start < end {
                nalus.push(&data[payload_start..end]);
            }
        }
    }

    nalus
}

/// Inspects an Annex-B H.264 access unit for SPS (type 7), PPS (type 8),
/// IDR slice (type 5), and VCL slices (types 1..=5).
pub fn analyze_h264_access_unit(data: &[u8]) -> H264AccessUnitInfo {
    let mut info = H264AccessUnitInfo::default();
    for nalu in parse_annex_b_nalus(data) {
        if nalu.is_empty() {
            continue;
        }
        let nal_type = nalu[0] & 0x1F;
        match nal_type {
            7 => info.sps = Some(nalu.to_vec()),
            8 => info.pps = Some(nalu.to_vec()),
            5 => {
                info.is_keyframe = true;
                info.has_vcl_slice = true;
            }
            1..=4 => {
                info.has_vcl_slice = true;
            }
            _ => {}
        }
    }
    info
}

#[inline]
fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

/// Number of NV12 GPU surfaces in the converter ring pool so async NVENC never races
/// against the next `VideoProcessorBlt` write.
const NV12_SURFACE_POOL_SIZE: usize = 6;

/// GPU-side BGRA -> NV12 color-space converter & scaler using `ID3D11VideoProcessor`.
///
/// Zero CPU copies: reads the VRAM desktop texture and writes directly into a VRAM
/// `DXGI_FORMAT_NV12` surface pool ready for zero-copy hardware H.264 encoding.
pub struct GpuBgraToNv12Converter {
    device: ID3D11Device,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
    fps: u32,
    nv12_pool: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    pool_index: usize,
    cached_input_ptr: usize,
    cached_input_view: Option<ID3D11VideoProcessorInputView>,
}

impl GpuBgraToNv12Converter {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src_width: u32,
        src_height: u32,
        dst_width: u32,
        dst_height: u32,
        fps: u32,
    ) -> Result<Self> {
        let video_device: ID3D11VideoDevice = device
            .cast()
            .context("D3D11 device does not expose ID3D11VideoDevice")?;
        let video_context: ID3D11VideoContext = context
            .cast()
            .context("D3D11 context does not expose ID3D11VideoContext")?;

        let (enumerator, processor) = Self::create_processor(
            &video_device,
            &video_context,
            src_width,
            src_height,
            dst_width,
            dst_height,
            fps,
        )?;

        let mut nv12_pool = Vec::with_capacity(NV12_SURFACE_POOL_SIZE);
        for _ in 0..NV12_SURFACE_POOL_SIZE {
            let tex = create_nv12_texture(device, dst_width, dst_height)?;
            let out_view = create_vp_output_view(&video_device, &enumerator, &tex)?;
            nv12_pool.push((tex, out_view));
        }

        Ok(Self {
            device: device.clone(),
            video_device,
            video_context,
            enumerator,
            processor,
            src_width,
            src_height,
            dst_width,
            dst_height,
            fps,
            nv12_pool,
            pool_index: 0,
            cached_input_ptr: 0,
            cached_input_view: None,
        })
    }

    fn create_processor(
        video_device: &ID3D11VideoDevice,
        video_context: &ID3D11VideoContext,
        src_width: u32,
        src_height: u32,
        dst_width: u32,
        dst_height: u32,
        fps: u32,
    ) -> Result<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)> {
        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: fps.max(1),
                Denominator: 1,
            },
            InputWidth: src_width.max(16),
            InputHeight: src_height.max(16),
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: fps.max(1),
                Denominator: 1,
            },
            OutputWidth: dst_width.max(16),
            OutputHeight: dst_height.max(16),
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };

        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content_desc) }
            .context("CreateVideoProcessorEnumerator failed")?;
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .context("CreateVideoProcessor failed")?;

        // Configure BT.709 color spaces: Full-range RGB input -> Studio-range (16-235) YCbCr NV12 output.
        // Bit layout of D3D11_VIDEO_PROCESSOR_COLOR_SPACE:
        //   bit 0: Usage (0=playback)
        //   bit 1: RGB_Range (0=full 0-255, 1=limited 16-235)
        //   bit 2: YCbCr_Matrix (0=BT.601, 1=BT.709)
        //   bit 3: YCbCr_xvYCC (0=conventional)
        //   bits 4..5: Nominal_Range (1=16-235 studio, 2=0-255 full)
        let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: (1 << 2) | (2 << 4), // Full-range RGB, BT.709
        };
        let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: (1 << 2) | (1 << 4), // Studio-range YCbCr, BT.709
        };

        let src_rect = RECT {
            left: 0,
            top: 0,
            right: src_width as i32,
            bottom: src_height as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: dst_width as i32,
            bottom: dst_height as i32,
        };

        unsafe {
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));
        }

        Ok((enumerator, processor))
    }

    /// Rebuilds the video processor if desktop capture resolution changed dynamically.
    fn ensure_input_dimensions(&mut self, src_width: u32, src_height: u32) -> Result<()> {
        if self.src_width == src_width && self.src_height == src_height {
            return Ok(());
        }
        log::info!(
            "Desktop source resolution changed {}x{} -> {}x{}; reconfiguring VideoProcessor",
            self.src_width,
            self.src_height,
            src_width,
            src_height
        );
        let (enumerator, processor) = Self::create_processor(
            &self.video_device,
            &self.video_context,
            src_width,
            src_height,
            self.dst_width,
            self.dst_height,
            self.fps,
        )?;
        self.enumerator = enumerator;
        self.processor = processor;
        self.src_width = src_width;
        self.src_height = src_height;
        self.cached_input_ptr = 0;
        self.cached_input_view = None;

        // Re-create output views bound to the new enumerator.
        let mut new_pool = Vec::with_capacity(self.nv12_pool.len());
        for (tex, _) in &self.nv12_pool {
            let out_view = create_vp_output_view(&self.video_device, &self.enumerator, tex)?;
            new_pool.push((tex.clone(), out_view));
        }
        self.nv12_pool = new_pool;
        Ok(())
    }

    /// Converts `input_bgra` on the GPU into the next NV12 surface from the ring pool
    /// and returns a handle to that NV12 `ID3D11Texture2D`.
    pub fn convert(
        &mut self,
        input_bgra: &ID3D11Texture2D,
        src_width: u32,
        src_height: u32,
    ) -> Result<ID3D11Texture2D> {
        self.ensure_input_dimensions(src_width, src_height)?;

        let input_ptr = input_bgra.as_raw() as usize;
        if self.cached_input_view.is_none() || self.cached_input_ptr != input_ptr {
            let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
            unsafe {
                self.video_device
                    .CreateVideoProcessorInputView(
                        input_bgra,
                        &self.enumerator,
                        &in_view_desc,
                        Some(&mut in_view),
                    )
                    .context("CreateVideoProcessorInputView failed")?;
            }
            self.cached_input_view = in_view;
            self.cached_input_ptr = input_ptr;
        }

        let in_view = self
            .cached_input_view
            .as_ref()
            .ok_or_else(|| anyhow!("missing VideoProcessor input view"))?;

        let idx = self.pool_index % self.nv12_pool.len();
        self.pool_index = self.pool_index.wrapping_add(1);
        let (nv12_tex, out_view) = &self.nv12_pool[idx];

        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: ptr::null_mut(),
            pInputSurface: ManuallyDrop::new(Some(in_view.clone())),
            ppFutureSurfaces: ptr::null_mut(),
            ppPastSurfacesRight: ptr::null_mut(),
            pInputSurfaceRight: ManuallyDrop::new(None),
            ppFutureSurfacesRight: ptr::null_mut(),
        };

        let blt_res = unsafe {
            self.video_context.VideoProcessorBlt(
                &self.processor,
                out_view,
                0,
                std::slice::from_ref(&stream),
            )
        };

        // Ensure the cloned input surface reference in `stream` is released cleanly.
        unsafe {
            ManuallyDrop::drop(&mut stream.pInputSurface);
            ManuallyDrop::drop(&mut stream.pInputSurfaceRight);
        }

        blt_res.context("VideoProcessorBlt (BGRA -> NV12) failed")?;
        let _ = &self.device;
        Ok(nv12_tex.clone())
    }
}

fn create_nv12_texture(device: &ID3D11Device, width: u32, height: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut tex))
            .context("failed to create NV12 D3D11 texture")?;
    }
    tex.ok_or_else(|| anyhow!("CreateTexture2D returned null NV12 texture"))
}

fn create_vp_output_view(
    video_device: &ID3D11VideoDevice,
    enumerator: &ID3D11VideoProcessorEnumerator,
    nv12_tex: &ID3D11Texture2D,
) -> Result<ID3D11VideoProcessorOutputView> {
    let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
        },
    };
    let mut out_view: Option<ID3D11VideoProcessorOutputView> = None;
    unsafe {
        video_device
            .CreateVideoProcessorOutputView(
                nv12_tex,
                enumerator,
                &out_view_desc,
                Some(&mut out_view),
            )
            .context("CreateVideoProcessorOutputView failed")?;
    }
    out_view.ok_or_else(|| anyhow!("CreateVideoProcessorOutputView returned null"))
}

/// Output produced by submitting a frame or draining the encoder.
pub struct EncoderOutput {
    /// Updated `VideoCodecConfig` if SPS/PPS were newly extracted or changed.
    pub codec_config: Option<VideoCodecConfig>,
    /// Encoded Annex-B H.264 packets ready for the replay buffer.
    pub packets: Vec<EncodedVideoPacket>,
}

/// RAII guard for `MFStartup` / `MFShutdown`.
struct MfSessionGuard;

impl MfSessionGuard {
    fn init() -> Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.context("MFStartup failed")?;
        Ok(Self)
    }
}

impl Drop for MfSessionGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

/// Hardware-accelerated Media Foundation H.264 encoder (NVENC on NVIDIA GPUs via
/// `IMFDXGIDeviceManager` zero-copy GPU input), with automatic software MFT fallback.
pub struct MfH264Encoder {
    _mf_guard: MfSessionGuard,
    config: VideoConfig,
    encoder_name: String,
    is_hardware: bool,
    is_async: bool,
    uses_dxgi_manager: bool,
    transform: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    _dxgi_manager: Option<IMFDXGIDeviceManager>,
    codec_api: Option<ICodecAPI>,
    in_stream_id: u32,
    out_stream_id: u32,
    mft_provides_output_samples: bool,
    output_buffer_size: u32,
    pending_input_requests: usize,
    /// CPU staging texture used ONLY if falling back to software CPU MFT.
    staging_nv12: Option<ID3D11Texture2D>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    // Codec parameter tracking
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    emitted_config: Option<VideoCodecConfig>,
    /// Buffered Annex-B header bytes if MFT ever emits parameter-sets-only sample before IDR.
    pending_param_prefix: Vec<u8>,
    frames_since_idr: u32,
    gop_frames: u32,
    frame_duration_100ns: i64,
    last_pts_100ns: i64,
}

impl MfH264Encoder {
    /// Initializes the H.264 encoder, strongly preferring the hardware MFT (e.g.
    /// `NVIDIA H.264 Encoder MFT`) bound to `device` via `IMFDXGIDeviceManager`.
    pub fn new(
        config: VideoConfig,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<Self> {
        let mf_guard = MfSessionGuard::init()?;

        if config.prefer_hardware {
            match Self::try_init_hardware(&mf_guard, &config, device, context) {
                Ok(enc) => {
                    log::info!(
                        "Video encoder selected: {} (hardware=true, zero-copy D3D11={})",
                        enc.encoder_name,
                        enc.uses_dxgi_manager
                    );
                    return Ok(enc);
                }
                Err(e) => {
                    log::warn!(
                        "Hardware H.264 MFT unavailable or failed to initialize ({e:#}); falling back to software MFT"
                    );
                }
            }
        }

        let enc = Self::init_software(mf_guard, &config, device, context)?;
        log::info!(
            "Video encoder selected: {} (hardware=false, software fallback)",
            enc.encoder_name
        );
        Ok(enc)
    }

    pub fn encoder_name(&self) -> &str {
        &self.encoder_name
    }

    pub fn is_hardware(&self) -> bool {
        self.is_hardware
    }

    pub fn uses_zero_copy_d3d11(&self) -> bool {
        self.uses_dxgi_manager
    }

    /// Returns the currently known `VideoCodecConfig` if SPS & PPS have been extracted.
    pub fn codec_config(&self) -> Option<VideoCodecConfig> {
        match (&self.sps, &self.pps) {
            (Some(sps), Some(pps)) => Some(VideoCodecConfig {
                width: self.config.width,
                height: self.config.height,
                fps: self.config.fps,
                sps: sps.clone(),
                pps: pps.clone(),
            }),
            _ => None,
        }
    }

    fn try_init_hardware(
        _mf_guard: &MfSessionGuard,
        config: &VideoConfig,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<Self> {
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };

        let mut raw_activates: *mut Option<IMFActivate> = ptr::null_mut();
        let mut count: u32 = 0;

        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(&out_info),
                &mut raw_activates,
                &mut count,
            )
            .context("MFTEnumEx(HARDWARE H.264) failed")?;
        }

        if count == 0 || raw_activates.is_null() {
            return Err(anyhow!("No hardware H.264 encoder MFT found"));
        }

        // Take ownership of all IMFActivate entries so we never leak COM references.
        let mut activates: Vec<IMFActivate> = Vec::with_capacity(count as usize);
        unsafe {
            let slice = std::slice::from_raw_parts_mut(raw_activates, count as usize);
            for slot in slice.iter_mut() {
                if let Some(act) = slot.take() {
                    activates.push(act);
                }
            }
            CoTaskMemFree(Some(raw_activates as *const _));
        }

        let mut last_err = anyhow!("All hardware H.264 MFT candidates failed");
        for activate in activates {
            let friendly_name = read_friendly_name(&activate)
                .unwrap_or_else(|| "Hardware H.264 Encoder MFT".to_string());
            log::debug!("Trying hardware H.264 MFT candidate: {}", friendly_name);

            let transform: IMFTransform = match unsafe { activate.ActivateObject() } {
                Ok(t) => t,
                Err(e) => {
                    last_err = anyhow!("ActivateObject failed for {}: {e:?}", friendly_name);
                    continue;
                }
            };

            // Acquire a fresh MFStartup refcount for the encoder instance we're building.
            let mf_guard = MfSessionGuard::init()?;
            match Self::configure_transform(
                mf_guard,
                config.clone(),
                friendly_name.clone(),
                true,
                transform,
                device,
                context,
            ) {
                Ok(enc) => return Ok(enc),
                Err(e) => {
                    log::warn!("Hardware MFT '{}' failed setup: {e:#}", friendly_name);
                    last_err = e;
                }
            }
        }

        Err(last_err)
    }

    fn init_software(
        mf_guard: MfSessionGuard,
        config: &VideoConfig,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<Self> {
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER) }
                .context("CoCreateInstance(CLSID_MSH264EncoderMFT) failed")?;

        Self::configure_transform(
            mf_guard,
            config.clone(),
            "Microsoft H.264 Video Encoder MFT (Software)".to_string(),
            false,
            transform,
            device,
            context,
        )
    }

    fn configure_transform(
        mf_guard: MfSessionGuard,
        config: VideoConfig,
        encoder_name: String,
        is_hardware: bool,
        transform: IMFTransform,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<Self> {
        // 1. Detect and unlock async MFT (mandatory for HW MFTs like NVIDIA H.264 MFT).
        let mut is_async = false;
        let mut d3d11_aware = false;
        if let Ok(attrs) = unsafe { transform.GetAttributes() } {
            if let Ok(async_flag) = unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) } {
                if async_flag != 0 {
                    is_async = true;
                    unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }
                        .context("failed to set MF_TRANSFORM_ASYNC_UNLOCK")?;
                }
            }
            if let Ok(aware) = unsafe { attrs.GetUINT32(&MF_SA_D3D11_AWARE) } {
                d3d11_aware = aware != 0;
            }
        }

        // 2. Bind IMFDXGIDeviceManager for zero-copy GPU texture encoding when hardware/D3D11-aware.
        let mut dxgi_manager: Option<IMFDXGIDeviceManager> = None;
        let mut uses_dxgi_manager = false;
        if is_hardware || d3d11_aware {
            let mut reset_token: u32 = 0;
            let mut mgr: Option<IMFDXGIDeviceManager> = None;
            unsafe {
                MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr)
                    .context("MFCreateDXGIDeviceManager failed")?;
            }
            if let Some(mgr) = mgr {
                unsafe {
                    mgr.ResetDevice(device, reset_token)
                        .context("IMFDXGIDeviceManager::ResetDevice failed")?;
                }
                let set_mgr_res = unsafe {
                    transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)
                };
                match set_mgr_res {
                    Ok(()) => {
                        uses_dxgi_manager = true;
                        dxgi_manager = Some(mgr);
                    }
                    Err(e) => {
                        if is_hardware {
                            return Err(anyhow!(
                                "MFT_MESSAGE_SET_D3D_MANAGER failed on HW MFT '{}': {e:?}",
                                encoder_name
                            ));
                        }
                        log::debug!(
                            "MFT_MESSAGE_SET_D3D_MANAGER unsupported on '{}': {e:?}",
                            encoder_name
                        );
                    }
                }
            }
        }

        // 3. Resolve stream IDs (E_NOTIMPL => default 0, 0).
        let (in_stream_id, out_stream_id) = get_stream_ids(&transform);

        // 4. Query ICodecAPI and apply low-latency / CBR / GOP settings before type negotiation.
        let codec_api: Option<ICodecAPI> = transform.cast().ok();
        let gop_frames = config.fps.saturating_mul(config.gop_secs.max(1)).max(1);
        if let Some(api) = codec_api.as_ref() {
            apply_codec_api_settings(api, &config, gop_frames);
        }

        // 5. Set OUTPUT media type FIRST (H.264), trying High profile then Main profile.
        let out_type_high = build_h264_output_type(&config, eAVEncH264VProfile_High.0 as u32)?;
        if let Err(e_high) = unsafe { transform.SetOutputType(out_stream_id, &out_type_high, 0) } {
            log::debug!("H.264 High profile rejected ({e_high:?}); trying Main profile");
            let out_type_main = build_h264_output_type(&config, eAVEncH264VProfile_Main.0 as u32)?;
            unsafe { transform.SetOutputType(out_stream_id, &out_type_main, 0) }
                .context("IMFTransform::SetOutputType(H.264) failed")?;
        }

        // 6. Set INPUT media type SECOND (NV12).
        let in_type = build_nv12_input_type(&config)?;
        unsafe { transform.SetInputType(in_stream_id, &in_type, 0) }
            .context("IMFTransform::SetInputType(NV12) failed")?;

        // Re-apply ICodecAPI settings after media types are set (some drivers latch settings post-SetInputType).
        if let Some(api) = codec_api.as_ref() {
            apply_codec_api_settings(api, &config, gop_frames);
        }

        // 7. Query output stream info to know whether MFT allocates its own output IMFSamples.
        let out_stream_info = unsafe { transform.GetOutputStreamInfo(out_stream_id) }
            .context("IMFTransform::GetOutputStreamInfo failed")?;
        let provides_mask = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
            | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
        let mft_provides_output_samples = (out_stream_info.dwFlags & provides_mask) != 0;
        let output_buffer_size = out_stream_info.cbSize.max(512 * 1024);

        // 8. Check if SPS/PPS are already available in MF_MT_MPEG_SEQUENCE_HEADER.
        let mut sps = None;
        let mut pps = None;
        if let Ok(cur_out_type) = unsafe { transform.GetOutputCurrentType(out_stream_id) } {
            if let Some((s, p)) = extract_sps_pps_from_media_type(&cur_out_type) {
                sps = Some(s);
                pps = Some(p);
            }
        }

        // 9. Acquire IMFMediaEventGenerator if async.
        let event_gen = if is_async {
            Some(
                transform
                    .cast::<IMFMediaEventGenerator>()
                    .context("Async MFT does not expose IMFMediaEventGenerator")?,
            )
        } else {
            None
        };

        // 10. Start streaming.
        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .context("MFT_MESSAGE_NOTIFY_BEGIN_STREAMING failed")?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .context("MFT_MESSAGE_NOTIFY_START_OF_STREAM failed")?;
        }

        // Allocate CPU staging texture only if NOT using zero-copy D3D11 manager.
        let staging_nv12 = if !uses_dxgi_manager {
            Some(create_staging_nv12_texture(device, config.width, config.height)?)
        } else {
            None
        };

        let frame_duration_100ns = (TICKS_PER_SEC / config.fps.max(1) as i64).max(1);

        let mut enc = Self {
            _mf_guard: mf_guard,
            config,
            encoder_name,
            is_hardware,
            is_async,
            uses_dxgi_manager,
            transform,
            event_gen,
            _dxgi_manager: dxgi_manager,
            codec_api,
            in_stream_id,
            out_stream_id,
            mft_provides_output_samples,
            output_buffer_size,
            pending_input_requests: 0,
            staging_nv12,
            device: device.clone(),
            context: context.clone(),
            sps,
            pps,
            emitted_config: None,
            pending_param_prefix: Vec::new(),
            frames_since_idr: 0,
            gop_frames,
            frame_duration_100ns,
            last_pts_100ns: -1,
        };

        // Drain any initial METransformNeedInput events queued right at start of stream.
        if enc.is_async {
            let mut dummy_packets = Vec::new();
            let _ = enc.poll_async_events_nonblocking(&mut dummy_packets);
        }

        Ok(enc)
    }

    /// Encodes one GPU-resident NV12 texture at timestamp `pts_100ns` and returns any
    /// encoded Annex-B H.264 packets ready immediately.
    pub fn encode_nv12(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        pts_100ns: i64,
    ) -> Result<EncoderOutput> {
        // Ensure strictly monotonic PTS.
        let pts = if self.last_pts_100ns >= 0 && pts_100ns <= self.last_pts_100ns {
            self.last_pts_100ns + 1
        } else {
            pts_100ns
        };
        self.last_pts_100ns = pts;

        let mut packets = Vec::new();

        // Belt-and-suspenders GOP enforcement: allow a small async pipeline latency grace
        // margin (+10 frames) so we don't duplicate NVENC's own periodic GOP IDR keyframe,
        // while still guaranteeing an IDR if a driver ever ignores CODECAPI_AVEncMPVGOPSize.
        if self.frames_since_idr >= self.gop_frames.saturating_add(10) {
            if let Some(api) = self.codec_api.as_ref() {
                let val = VARIANT::from(1u32);
                let _ = unsafe { api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &val) };
            }
            self.frames_since_idr = 0;
        }

        let sample = self.create_input_sample(nv12_texture, pts)?;

        if self.is_async {
            // Wait (with bounded timeout) for METransformNeedInput while draining any outputs.
            self.wait_for_need_input(&mut packets, Duration::from_millis(250))?;
            if self.pending_input_requests == 0 {
                log::warn!("Async HW MFT did not emit METransformNeedInput within 250ms; dropping frame");
                return Ok(self.finish_output(packets));
            }
            self.pending_input_requests -= 1;
            unsafe { self.transform.ProcessInput(self.in_stream_id, &sample, 0) }
                .context("Async MFT ProcessInput failed")?;

            // Immediately drain any ready outputs without blocking the capture pacing loop.
            self.poll_async_events_nonblocking(&mut packets)?;
        } else {
            // Synchronous software MFT path.
            unsafe { self.transform.ProcessInput(self.in_stream_id, &sample, 0) }
                .context("Sync MFT ProcessInput failed")?;
            self.drain_sync_outputs(&mut packets)?;
        }

        self.frames_since_idr = self.frames_since_idr.saturating_add(1);
        Ok(self.finish_output(packets))
    }

    /// Flushes remaining frames from the encoder on shutdown.
    pub fn drain(&mut self) -> Result<EncoderOutput> {
        let mut packets = Vec::new();
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }

        if self.is_async {
            let deadline = Instant::now() + Duration::from_millis(300);
            while Instant::now() < deadline {
                let Some(event_gen) = self.event_gen.clone() else {
                    break;
                };
                match unsafe { event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Ok(ev) => {
                        let ev_type = unsafe { ev.GetType() }.unwrap_or(0);
                        if ev_type == METransformHaveOutput.0 as u32 {
                            let _ = self.pull_one_output(&mut packets);
                        } else if ev_type == METransformDrainComplete.0 as u32 {
                            break;
                        }
                    }
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        } else {
            let _ = self.drain_sync_outputs(&mut packets);
        }

        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }

        Ok(self.finish_output(packets))
    }

    fn create_input_sample(
        &self,
        nv12_texture: &ID3D11Texture2D,
        pts_100ns: i64,
    ) -> Result<IMFSample> {
        let sample = unsafe { MFCreateSample() }.context("MFCreateSample failed")?;

        let buffer: IMFMediaBuffer = if self.uses_dxgi_manager {
            // Zero-copy GPU path: wrap the VRAM NV12 texture directly as an MF DXGI surface buffer.
            let buf = unsafe {
                MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_texture, 0, false)
            }
            .context("MFCreateDXGISurfaceBuffer failed")?;

            // Essential: initialize buffer current length from IMF2DBuffer::GetContiguousLength.
            if let Ok(buf2d) = buf.cast::<IMF2DBuffer>() {
                if let Ok(len) = unsafe { buf2d.GetContiguousLength() } {
                    let _ = unsafe { buf.SetCurrentLength(len) };
                }
            } else {
                let expected = self.config.width * self.config.height * 3 / 2;
                let _ = unsafe { buf.SetCurrentLength(expected) };
            }
            buf
        } else {
            // Software fallback path: copy NV12 texture to CPU staging buffer.
            let staging = self
                .staging_nv12
                .as_ref()
                .ok_or_else(|| anyhow!("missing CPU staging texture for software fallback"))?;
            let w = self.config.width as usize;
            let h = self.config.height as usize;
            let total_bytes = (w * h * 3 / 2) as u32;

            let buf = unsafe { MFCreateMemoryBuffer(total_bytes) }
                .context("MFCreateMemoryBuffer failed")?;

            unsafe {
                self.context.CopyResource(staging, nv12_texture);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .context("Map staging NV12 texture failed")?;

                let mut dst_ptr: *mut u8 = ptr::null_mut();
                let lock_res = buf.Lock(&mut dst_ptr, None, None);
                if lock_res.is_ok() && !dst_ptr.is_null() {
                    let pitch = mapped.RowPitch as usize;
                    let src_base = mapped.pData as *const u8;
                    // Copy Y plane (h rows of w bytes)
                    for row in 0..h {
                        ptr::copy_nonoverlapping(
                            src_base.add(row * pitch),
                            dst_ptr.add(row * w),
                            w,
                        );
                    }
                    // Copy interleaved UV plane (h/2 rows of w bytes)
                    let uv_src = src_base.add(h * pitch);
                    let uv_dst = dst_ptr.add(h * w);
                    for row in 0..(h / 2) {
                        ptr::copy_nonoverlapping(
                            uv_src.add(row * pitch),
                            uv_dst.add(row * w),
                            w,
                        );
                    }
                    let _ = buf.Unlock();
                    let _ = buf.SetCurrentLength(total_bytes);
                }
                self.context.Unmap(staging, 0);
            }
            buf
        };

        unsafe {
            sample
                .AddBuffer(&buffer)
                .context("IMFSample::AddBuffer failed")?;
            sample
                .SetSampleTime(pts_100ns)
                .context("IMFSample::SetSampleTime failed")?;
            sample
                .SetSampleDuration(self.frame_duration_100ns)
                .context("IMFSample::SetSampleDuration failed")?;
        }

        let _ = &self.device;
        Ok(sample)
    }

    fn wait_for_need_input(
        &mut self,
        packets: &mut Vec<EncodedVideoPacket>,
        timeout: Duration,
    ) -> Result<()> {
        let deadline = Instant::now() + timeout;
        while self.pending_input_requests == 0 {
            let processed = self.poll_async_events_nonblocking(packets)?;
            if self.pending_input_requests > 0 {
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            if !processed {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(())
    }

    fn poll_async_events_nonblocking(&mut self, packets: &mut Vec<EncodedVideoPacket>) -> Result<bool> {
        let Some(event_gen) = self.event_gen.clone() else {
            return Ok(false);
        };
        let mut any = false;
        loop {
            match unsafe { event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(ev) => {
                    any = true;
                    let ev_type = unsafe { ev.GetType() }.context("IMFMediaEvent::GetType failed")?;
                    if ev_type == METransformNeedInput.0 as u32 {
                        self.pending_input_requests = self.pending_input_requests.saturating_add(1);
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        self.pull_one_output(packets)?;
                    } else if ev_type == METransformDrainComplete.0 as u32 {
                        log::debug!("Async MFT reported METransformDrainComplete");
                    }
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(e) => {
                    return Err(e).context("IMFMediaEventGenerator::GetEvent failed");
                }
            }
        }
        Ok(any)
    }

    fn drain_sync_outputs(&mut self, packets: &mut Vec<EncodedVideoPacket>) -> Result<()> {
        loop {
            match self.pull_one_output(packets) {
                Ok(true) => continue,
                Ok(false) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Calls `IMFTransform::ProcessOutput` once, extracts the Annex-B bitstream,
    /// parses SPS/PPS/IDR flags, and appends to `packets`.
    /// Returns `Ok(true)` if an output sample was retrieved, `Ok(false)` if `NEED_MORE_INPUT`.
    fn pull_one_output(&mut self, packets: &mut Vec<EncodedVideoPacket>) -> Result<bool> {
        let prealloc_sample = if self.mft_provides_output_samples {
            None
        } else {
            let s = unsafe { MFCreateSample() }.context("MFCreateSample(output) failed")?;
            let b = unsafe { MFCreateMemoryBuffer(self.output_buffer_size) }
                .context("MFCreateMemoryBuffer(output) failed")?;
            unsafe { s.AddBuffer(&b)? };
            Some(s)
        };

        let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: self.out_stream_id,
            pSample: ManuallyDrop::new(prealloc_sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status: u32 = 0;

        let res = unsafe { self.transform.ProcessOutput(0, &mut out_buf, &mut status) };

        // ALWAYS take ownership out of ManuallyDrop to avoid COM reference leaks!
        let sample_opt = unsafe { ManuallyDrop::take(&mut out_buf[0].pSample) };
        let _events_opt = unsafe { ManuallyDrop::take(&mut out_buf[0].pEvents) };

        match res {
            Ok(()) => {
                if let Some(sample) = sample_opt {
                    self.extract_sample(sample, packets)?;
                }
                Ok(true)
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(false),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                log::info!("H.264 MFT signaled MF_E_TRANSFORM_STREAM_CHANGE; renegotiating output type");
                if let Ok(new_type) = unsafe { self.transform.GetOutputAvailableType(self.out_stream_id, 0) } {
                    unsafe { self.transform.SetOutputType(self.out_stream_id, &new_type, 0) }
                        .context("SetOutputType after STREAM_CHANGE failed")?;
                    if let Some((s, p)) = extract_sps_pps_from_media_type(&new_type) {
                        self.sps = Some(s);
                        self.pps = Some(p);
                    }
                }
                Ok(true)
            }
            Err(e) => Err(e).context("IMFTransform::ProcessOutput failed"),
        }
    }

    fn extract_sample(
        &mut self,
        sample: IMFSample,
        packets: &mut Vec<EncodedVideoPacket>,
    ) -> Result<()> {
        let contiguous = unsafe { sample.ConvertToContiguousBuffer() }
            .context("IMFSample::ConvertToContiguousBuffer failed")?;

        let mut ptr_data: *mut u8 = ptr::null_mut();
        let mut cur_len: u32 = 0;
        let bytes = unsafe {
            contiguous
                .Lock(&mut ptr_data, None, Some(&mut cur_len))
                .context("IMFMediaBuffer::Lock failed")?;
            let slice = if !ptr_data.is_null() && cur_len > 0 {
                std::slice::from_raw_parts(ptr_data, cur_len as usize).to_vec()
            } else {
                Vec::new()
            };
            let _ = contiguous.Unlock();
            slice
        };

        if bytes.is_empty() {
            return Ok(());
        }

        let pts_100ns = unsafe { sample.GetSampleTime() }.unwrap_or(self.last_pts_100ns.max(0));
        let duration_100ns = unsafe { sample.GetSampleDuration() }
            .ok()
            .filter(|&d| d > 0)
            .unwrap_or(self.frame_duration_100ns);
        let clean_point = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }
            .map(|v| v != 0)
            .unwrap_or(false);

        let info = analyze_h264_access_unit(&bytes);
        if let Some(sps) = info.sps {
            self.sps = Some(sps);
        }
        if let Some(pps) = info.pps {
            self.pps = Some(pps);
        }

        // If the MFT emitted a parameter-set-only sample (no VCL slice), stash it so it
        // gets prepended to the immediately following IDR frame.
        if !info.has_vcl_slice {
            self.pending_param_prefix.extend_from_slice(&bytes);
            return Ok(());
        }

        let data = if self.pending_param_prefix.is_empty() {
            bytes
        } else {
            let mut combined = std::mem::take(&mut self.pending_param_prefix);
            combined.extend_from_slice(&bytes);
            combined
        };

        // Per types.rs spec: `is_keyframe` is true on IDR slice (NAL type 5).
        let is_keyframe = info.is_keyframe;
        if is_keyframe {
            self.frames_since_idr = 0;
        } else if clean_point {
            log::debug!("Sample marked CleanPoint without IDR NAL type 5; keeping is_keyframe=false");
        }

        // B-frames are disabled (AVEncMPVDefaultBPictureCount = 0), so DTS == PTS.
        packets.push(EncodedVideoPacket {
            pts_100ns,
            dts_100ns: pts_100ns,
            duration_100ns,
            is_keyframe,
            data,
        });

        Ok(())
    }

    fn finish_output(&mut self, packets: Vec<EncodedVideoPacket>) -> EncoderOutput {
        let mut codec_config = None;
        if let Some(cfg) = self.codec_config() {
            if self.emitted_config.as_ref() != Some(&cfg) {
                self.emitted_config = Some(cfg.clone());
                codec_config = Some(cfg);
            }
        }
        EncoderOutput {
            codec_config,
            packets,
        }
    }
}

fn get_stream_ids(transform: &IMFTransform) -> (u32, u32) {
    let mut in_ids = [0u32; 1];
    let mut out_ids = [0u32; 1];
    match unsafe { transform.GetStreamIDs(&mut in_ids, &mut out_ids) } {
        Ok(()) => (in_ids[0], out_ids[0]),
        Err(e) if e.code() == E_NOTIMPL => (0, 0),
        Err(_) => (0, 0),
    }
}

fn apply_codec_api_settings(api: &ICodecAPI, config: &VideoConfig, gop_frames: u32) {
    let set_u32 = |guid: &GUID, val: u32, name: &str| {
        let v = VARIANT::from(val);
        if let Err(e) = unsafe { api.SetValue(guid, &v) } {
            log::debug!("ICodecAPI::SetValue({name}={val}) ignored: {e:?}");
        }
    };
    let set_bool = |guid: &GUID, val: bool, name: &str| {
        let v = VARIANT::from(val);
        if let Err(e) = unsafe { api.SetValue(guid, &v) } {
            log::debug!("ICodecAPI::SetValue({name}={val}) ignored: {e:?}");
        }
    };

    // CBR ensures deterministic RAM ring-buffer memory usage (e.g. 18 Mbps * 30s ≈ 67.5 MB).
    set_u32(
        &CODECAPI_AVEncCommonRateControlMode,
        eAVEncCommonRateControlMode_CBR.0 as u32,
        "RateControlMode=CBR",
    );
    set_u32(
        &CODECAPI_AVEncCommonMeanBitRate,
        config.bitrate_bps,
        "MeanBitRate",
    );
    set_u32(&CODECAPI_AVEncMPVGOPSize, gop_frames, "GOPSize");
    // Disable B-frames so DTS == PTS and latency stays minimal.
    set_u32(
        &CODECAPI_AVEncMPVDefaultBPictureCount,
        0,
        "DefaultBPictureCount",
    );
    set_bool(&CODECAPI_AVLowLatencyMode, true, "LowLatencyMode");
    set_bool(&CODECAPI_AVEncH264CABACEnable, true, "H264CABACEnable");
}

fn build_h264_output_type(config: &VideoConfig, profile: u32) -> Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType() }.context("MFCreateMediaType(H.264) failed")?;
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        mt.SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate_bps)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(config.width, config.height))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(config.fps, 1))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
        mt.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
        let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
    }
    Ok(mt)
}

fn build_nv12_input_type(config: &VideoConfig) -> Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType() }.context("MFCreateMediaType(NV12) failed")?;
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(config.width, config.height))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(config.fps, 1))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
        let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
    }
    Ok(mt)
}

fn extract_sps_pps_from_media_type(mt: &IMFMediaType) -> Option<(Vec<u8>, Vec<u8>)> {
    let blob_len = unsafe { mt.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }.ok()?;
    if blob_len == 0 {
        return None;
    }
    let mut buf = vec![0u8; blob_len as usize];
    unsafe { mt.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None) }.ok()?;
    let info = analyze_h264_access_unit(&buf);
    match (info.sps, info.pps) {
        (Some(s), Some(p)) => Some((s, p)),
        _ => None,
    }
}

fn read_friendly_name(activate: &IMFActivate) -> Option<String> {
    let mut pwstr = windows::core::PWSTR::null();
    let mut len: u32 = 0;
    unsafe {
        activate
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pwstr, &mut len)
            .ok()?;
        let s = if !pwstr.is_null() {
            pwstr.to_string().ok()
        } else {
            None
        };
        CoTaskMemFree(Some(pwstr.as_ptr() as *const _));
        s
    }
}

fn create_staging_nv12_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut tex))
            .context("failed to create CPU staging NV12 texture")?;
    }
    tex.ok_or_else(|| anyhow!("CreateTexture2D returned null staging NV12 texture"))
}
