use std::ffi::OsStr;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use windows::core::{Interface, GUID, PCWSTR, PROPVARIANT, VARIANT};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_PeakConstrainedVBR, eAVEncH264VProfile_High,
    CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncH264CABACEnable, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, ICodecAPI, IMFAttributes, IMFMediaType, IMFSample, IMFSinkWriter,
    IMFSourceReader, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateAttributes, MFCreateMediaType,
    MFCreateSinkWriterFromURL, MFCreateSourceReaderFromURL, MFMediaType_Audio, MFMediaType_Video,
    MFNominalRange_16_235, MFShutdown, MFStartup, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoFormat_RGB32, MFVideoInterlace_Progressive, MFVideoPrimaries_BT709,
    MFVideoTransFunc_709, MFVideoTransferMatrix_BT709, MFSTARTUP_NOSOCKET,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AVG_BITRATE,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX,
    MF_PD_DURATION, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SINK_WRITER_DISABLE_THROTTLING,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_STREAMTICK, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_ANY_STREAM, MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READER_MEDIASOURCE, MF_VERSION,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

/// Target size for Discord (< 10 MB limit, pushing close to budget with automatic VBR overshoot retry).
pub const DISCORD_TARGET_BYTES: u64 = (9.45 * 1024.0 * 1024.0) as u64;
pub const DISCORD_LIMIT_BYTES: u64 = 10 * 1024 * 1024;
const DISCORD_RETRY_THRESHOLD_BYTES: u64 = (9.95 * 1024.0 * 1024.0) as u64;
const CONTAINER_OVERHEAD_FACTOR: f64 = 1.03;
const HNS_PER_SEC: f64 = 10_000_000.0;

#[derive(Debug, Clone)]
pub struct ClipEntry {
    pub path: PathBuf,
    pub file_name: String,
    pub size_bytes: u64,
    pub duration_secs: Option<f64>,
    pub modified: Option<SystemTime>,
}

#[derive(Debug, Clone)]
pub struct ClipMetadata {
    pub duration_secs: f64,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub has_audio: bool,
    pub audio_sample_rate: u32,
    pub audio_channels: u32,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct PreviewFrame {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordEncodePlan {
    pub width: u32,
    pub height: u32,
    pub target_fps: u32,
    pub video_bitrate_bps: u32,
    pub audio_bitrate_bps: u32,
    pub projected_size_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct ExportResult {
    pub output_path: PathBuf,
    pub size_bytes: u64,
}

struct MfGuard {
    com_uninit: bool,
    mf_started: bool,
}

impl MfGuard {
    fn init() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_uninit = if hr.is_ok() {
            true
        } else if hr == RPC_E_CHANGED_MODE {
            false
        } else {
            return Err(format!("CoInitializeEx failed: {hr:?}"));
        };

        if let Err(e) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) } {
            if com_uninit {
                unsafe { CoUninitialize() };
            }
            return Err(format!("MFStartup failed: {e}"));
        }

        Ok(Self {
            com_uninit,
            mf_started: true,
        })
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        if self.mf_started {
            let _ = unsafe { MFShutdown() };
        }
        if self.com_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

fn unpack_u32_pair(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
}

fn make_even(v: u32) -> u32 {
    (v & !1).max(16)
}

fn scale_to_fit(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let sw = src_w.max(16);
    let sh = src_h.max(16);
    if sw <= max_w && sh <= max_h {
        return (make_even(sw), make_even(sh));
    }
    let scale = (max_w as f64 / sw as f64).min(max_h as f64 / sh as f64);
    let nw = make_even((sw as f64 * scale).round() as u32);
    let nh = make_even((sh as f64 * scale).round() as u32);
    (nw, nh)
}

/// Computes target resolution, frame rate, and H.264/AAC bitrates to keep an exported clip
/// safely under Discord's 10 MB upload limit (targeting 9.45 MB) while maximizing bits-per-pixel.
pub fn compute_discord_plan(
    src_w: u32,
    src_h: u32,
    src_fps: u32,
    duration_secs: f64,
    has_audio: bool,
) -> DiscordEncodePlan {
    let dur = duration_secs.max(0.5);
    let target_bytes = DISCORD_TARGET_BYTES as f64;
    let usable_bits = (target_bytes / CONTAINER_OVERHEAD_FACTOR) * 8.0;

    let audio_bitrate_bps: u32 = if !has_audio {
        0
    } else if dur <= 25.0 {
        128_000
    } else {
        96_000
    };

    let total_bps = usable_bits / dur;
    let raw_video_bps = (total_bps - audio_bitrate_bps as f64).max(200_000.0);
    let video_bitrate_bps = (raw_video_bps as u32).clamp(200_000, 14_000_000);

    let clamped_src_fps = src_fps.clamp(1, 60);
    let ((width, height), target_fps) = if video_bitrate_bps >= 4_500_000 {
        (scale_to_fit(src_w, src_h, 1920, 1080), clamped_src_fps)
    } else if video_bitrate_bps >= 2_600_000 {
        (
            scale_to_fit(src_w, src_h, 1920, 1080),
            clamped_src_fps.min(30),
        )
    } else if video_bitrate_bps >= 1_100_000 {
        (
            scale_to_fit(src_w, src_h, 1280, 720),
            clamped_src_fps.min(30),
        )
    } else {
        (
            scale_to_fit(src_w, src_h, 960, 540),
            clamped_src_fps.min(30),
        )
    };

    let projected_bytes = (((video_bitrate_bps as f64 + audio_bitrate_bps as f64) * dur) / 8.0
        * CONTAINER_OVERHEAD_FACTOR)
        .round() as u64;

    DiscordEncodePlan {
        width,
        height,
        target_fps,
        video_bitrate_bps,
        audio_bitrate_bps,
        projected_size_bytes: projected_bytes,
    }
}

/// Scans `dir` for `.mp4` clips sorted newest-first, probing each clip's duration via MF.
pub fn scan_clips(dir: &Path) -> Result<Vec<ClipEntry>, String> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let read_dir = fs::read_dir(dir).map_err(|e| format!("Failed to read folder: {e}"))?;
    let mut entries = Vec::new();

    for item in read_dir.flatten() {
        let path = item.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // Skip temporary files
        if name.starts_with('.') {
            continue;
        }
        let is_mp4 = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"));
        if !is_mp4 {
            continue;
        }
        let meta = item.metadata().ok();
        let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let modified = meta.and_then(|m| m.modified().ok());
        let file_name = name.to_string();
        entries.push(ClipEntry {
            path,
            file_name,
            size_bytes,
            duration_secs: None,
            modified,
        });
    }

    // Sort newest-first, tie-break by filename descending.
    entries.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| b.file_name.cmp(&a.file_name))
    });

    // Probe durations quickly using a single MF session.
    if !entries.is_empty() {
        if let Ok(_mf) = MfGuard::init() {
            for entry in &mut entries {
                entry.duration_secs = probe_duration_fast(&entry.path).ok();
            }
        }
    }

    Ok(entries)
}

fn probe_duration_fast(path: &Path) -> Result<f64, String> {
    let wide = to_wide_null(path.as_os_str());
    unsafe {
        let reader = MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), None)
            .map_err(|e| format!("MFCreateSourceReaderFromURL failed: {e}"))?;
        let prop = reader
            .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
            .map_err(|e| format!("GetPresentationAttribute(DURATION) failed: {e}"))?;
        let dur_100ns = u64::try_from(&prop).unwrap_or(0);
        Ok(dur_100ns as f64 / HNS_PER_SEC)
    }
}

/// Discovers the first video and first audio stream indices on an `IMFSourceReader`.
fn find_stream_indices(reader: &IMFSourceReader) -> (Option<u32>, Option<u32>) {
    let mut video_idx = None;
    let mut audio_idx = None;
    let mut idx = 0u32;
    loop {
        let Ok(mt) = (unsafe { reader.GetNativeMediaType(idx, 0) }) else {
            break;
        };
        if let Ok(major) = unsafe { mt.GetGUID(&MF_MT_MAJOR_TYPE) } {
            if major == MFMediaType_Video && video_idx.is_none() {
                video_idx = Some(idx);
            } else if major == MFMediaType_Audio && audio_idx.is_none() {
                audio_idx = Some(idx);
            }
        }
        idx += 1;
        if idx > 16 {
            break;
        }
    }
    (video_idx, audio_idx)
}

/// Probes full video/audio metadata for an MP4 clip via Media Foundation.
pub fn probe_clip(path: &Path) -> Result<ClipMetadata, String> {
    let _mf = MfGuard::init()?;
    let wide = to_wide_null(path.as_os_str());

    unsafe {
        let reader = MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), None)
            .map_err(|e| format!("Failed to open clip: {e}"))?;

        let dur_prop = reader
            .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
            .map_err(|e| format!("Failed to read clip duration: {e}"))?;
        let duration_secs = u64::try_from(&dur_prop).unwrap_or(0) as f64 / HNS_PER_SEC;

        let (video_idx, audio_idx) = find_stream_indices(&reader);
        let v_idx = video_idx.ok_or_else(|| "Clip contains no video stream".to_string())?;
        let v_mt = reader
            .GetNativeMediaType(v_idx, 0)
            .map_err(|e| format!("Failed to read video media type: {e}"))?;

        let (width, height) = v_mt
            .GetUINT64(&MF_MT_FRAME_SIZE)
            .map(unpack_u32_pair)
            .unwrap_or((1920, 1080));
        let (fps_num, fps_den) = v_mt
            .GetUINT64(&MF_MT_FRAME_RATE)
            .ok()
            .map(unpack_u32_pair)
            .filter(|&(n, d)| n > 0 && d > 0)
            .unwrap_or((60, 1));

        let (has_audio, audio_sample_rate, audio_channels) = if let Some(a_idx) = audio_idx {
            if let Ok(a_mt) = reader.GetNativeMediaType(a_idx, 0) {
                let sr = a_mt
                    .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                    .unwrap_or(48_000);
                let ch = a_mt.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(2);
                (true, sr, ch)
            } else {
                (false, 48_000, 2)
            }
        } else {
            (false, 48_000, 2)
        };

        Ok(ClipMetadata {
            duration_secs,
            width,
            height,
            fps_num,
            fps_den,
            has_audio,
            audio_sample_rate,
            audio_channels,
        })
    }
}

/// Decodes a single video frame near `time_secs` via `IMFSourceReader` (`MFVideoFormat_RGB32`),
/// converts BGRA/BGRX -> RGBA, and cleanly downscales to fit within `max_w x max_h`.
#[allow(dead_code)]
pub fn decode_preview_frame(
    path: &Path,
    time_secs: f64,
    max_w: u32,
    max_h: u32,
) -> Result<PreviewFrame, String> {
    let _mf = MfGuard::init()?;
    let wide = to_wide_null(path.as_os_str());

    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 2)
            .map_err(|e| format!("MFCreateAttributes failed: {e}"))?;
        let attrs = attrs.ok_or_else(|| "MFCreateAttributes returned None".to_string())?;
        attrs
            .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
            .map_err(|e| format!("Failed to enable video processing: {e}"))?;

        let reader = MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), &attrs)
            .map_err(|e| format!("Failed to open clip for preview: {e}"))?;

        // Select only the video stream.
        reader
            .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
            .map_err(|e| format!("SetStreamSelection(ALL, false) failed: {e}"))?;
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)
            .map_err(|e| format!("SetStreamSelection(VIDEO, true) failed: {e}"))?;

        // Request RGB32 output from MF's built-in video processor.
        let rgb_type: IMFMediaType =
            MFCreateMediaType().map_err(|e| format!("MFCreateMediaType failed: {e}"))?;
        rgb_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("SetGUID(MAJOR_TYPE) failed: {e}"))?;
        rgb_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .map_err(|e| format!("SetGUID(RGB32) failed: {e}"))?;
        reader
            .SetCurrentMediaType(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                None,
                &rgb_type,
            )
            .map_err(|e| format!("SetCurrentMediaType(RGB32) failed: {e}"))?;

        // Seek to requested position (clamped >= 0).
        let target_hns = (time_secs.max(0.0) * HNS_PER_SEC).round() as i64;
        let seek_prop = PROPVARIANT::from(target_hns);
        let _ = reader.SetCurrentPosition(&GUID::zeroed(), &seek_prop);

        // Read until we reach target_hns (or hit EOF / step budget).
        // Keeping `last_sample` ensures we still return a valid frame near EOF.
        let mut chosen_sample: Option<IMFSample> = None;
        for _ in 0..180 {
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample: Option<IMFSample> = None;
            reader
                .ReadSample(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample),
                )
                .map_err(|e| format!("ReadSample failed: {e}"))?;

            if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                break;
            }
            if (flags & MF_SOURCE_READERF_STREAMTICK.0 as u32) != 0 {
                continue;
            }
            if let Some(s) = sample {
                chosen_sample = Some(s);
                if ts + 150_000 >= target_hns {
                    break;
                }
            }
        }

        let sample = chosen_sample.ok_or_else(|| "No video frame decoded".to_string())?;
        let cur_mt = reader
            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
            .map_err(|e| format!("GetCurrentMediaType failed: {e}"))?;
        let (src_w, src_h) = cur_mt
            .GetUINT64(&MF_MT_FRAME_SIZE)
            .map(unpack_u32_pair)
            .map_err(|e| format!("Missing MF_MT_FRAME_SIZE: {e}"))?;
        if src_w == 0 || src_h == 0 {
            return Err("Decoded frame has zero dimensions".to_string());
        }

        let default_stride = cur_mt
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|v| v as i32)
            .unwrap_or((src_w * 4) as i32);
        let bottom_up = default_stride < 0;
        let stride = default_stride.unsigned_abs() as usize;

        let buffer = sample
            .ConvertToContiguousBuffer()
            .map_err(|e| format!("ConvertToContiguousBuffer failed: {e}"))?;

        let mut data_ptr = std::ptr::null_mut();
        let mut max_len = 0u32;
        let mut cur_len = 0u32;
        buffer
            .Lock(&mut data_ptr, Some(&mut max_len), Some(&mut cur_len))
            .map_err(|e| format!("IMFMediaBuffer::Lock failed: {e}"))?;

        let result = (|| -> Result<PreviewFrame, String> {
            let slice = std::slice::from_raw_parts(data_ptr, cur_len as usize);
            let min_needed = stride.saturating_mul(src_h as usize);
            if slice.len() < min_needed {
                return Err("Decoded frame buffer shorter than expected".to_string());
            }

            let scale = (max_w.max(1) as f64 / src_w as f64)
                .min(max_h.max(1) as f64 / src_h as f64)
                .min(1.0);
            let dst_w = ((src_w as f64 * scale).round() as usize).max(1);
            let dst_h = ((src_h as f64 * scale).round() as usize).max(1);

            let mut rgba = vec![0u8; dst_w * dst_h * 4];
            let src_w_usize = src_w as usize;
            let src_h_usize = src_h as usize;

            for dy in 0..dst_h {
                let sy_top = (dy * src_h_usize) / dst_h;
                let sy = if bottom_up {
                    src_h_usize - 1 - sy_top
                } else {
                    sy_top
                };
                let row = &slice[sy * stride..sy * stride + src_w_usize * 4];
                let dst_row = &mut rgba[dy * dst_w * 4..(dy + 1) * dst_w * 4];

                for dx in 0..dst_w {
                    let sx = (dx * src_w_usize) / dst_w;
                    let si = sx * 4;
                    let di = dx * 4;
                    // MFVideoFormat_RGB32 is BGRX in memory on little-endian Windows.
                    dst_row[di] = row[si + 2];
                    dst_row[di + 1] = row[si + 1];
                    dst_row[di + 2] = row[si];
                    dst_row[di + 3] = 255;
                }
            }

            Ok(PreviewFrame {
                width: dst_w,
                height: dst_h,
                rgba,
            })
        })();

        let _ = buffer.Unlock();
        result
    }
}

/// Sanitizes a user-provided output filename stem for Windows:
/// strips any trailing `.mp4` extension (case-insensitive), replaces forbidden
/// characters (`\ / : * ? " < > |`) and control chars with `_`, and trims whitespace/dots.
pub fn sanitize_filename_stem(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_ext = if trimmed.len() >= 4
        && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case(".mp4")
    {
        &trimmed[..trimmed.len() - 4]
    } else {
        trimmed
    };

    let cleaned: String = without_ext
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            _ => c,
        })
        .collect();

    cleaned
        .trim_matches(|c: char| c.is_whitespace() || c == '.')
        .to_string()
}

/// Derives an export path inside `edit_dir` (e.g. `<output_dir>\Edit`):
/// - If `custom_name` is empty or unchanged from the input clip's stem, appends `default_suffix` (`_trim` / `_discord`).
/// - If `custom_name` differs, uses the sanitized custom name directly.
/// - Automatically appends `_2`, `_3`, ... if a file with that name already exists so nothing is clobbered.
pub fn derive_edit_output_path(
    input: &Path,
    edit_dir: &Path,
    custom_name: &str,
    default_suffix: &str,
) -> PathBuf {
    let orig_stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let sanitized = sanitize_filename_stem(custom_name);

    let base_stem = if sanitized.is_empty() || sanitized == orig_stem {
        format!("{orig_stem}{default_suffix}")
    } else {
        sanitized
    };

    let first = edit_dir.join(format!("{base_stem}.mp4"));
    if !first.exists() {
        return first;
    }

    for n in 2u32..10_000 {
        let candidate = edit_dir.join(format!("{base_stem}_{n}.mp4"));
        if !candidate.exists() {
            return candidate;
        }
    }
    first
}

/// Applies explicit BT.709 limited-range (16-235) progressive color space metadata
/// to a Media Foundation video media type so NV12 conversion and H.264 VUI match.
unsafe fn apply_bt709_color_metadata(mt: &IMFMediaType) {
    let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
    let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
    let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
    let _ = mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
    let _ = mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
    let _ = mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1));
}

/// Trims `input` to `[start_secs..end_secs]` keeping original resolution & high quality.
pub fn trim_clip(
    input: &Path,
    output: &Path,
    start_secs: f64,
    end_secs: f64,
    progress_cb: impl FnMut(f32),
) -> Result<ExportResult, String> {
    let meta = probe_clip(input)?;
    let (start, end) = clamp_trim_range(start_secs, end_secs, meta.duration_secs)?;

    // High-quality target bitrate matching source resolution.
    let video_bps = if meta.width >= 2560 {
        24_000_000
    } else if meta.width >= 1920 {
        16_000_000
    } else {
        10_000_000
    };
    let audio_bps = if meta.has_audio { 192_000 } else { 0 };

    transcode_clip(
        input,
        output,
        &meta,
        start,
        end,
        make_even(meta.width),
        make_even(meta.height),
        meta.fps_num,
        meta.fps_den,
        video_bps,
        audio_bps,
        progress_cb,
    )
}

/// Trims & compresses `input` `[start_secs..end_secs]` to stay safely under Discord's 10 MB limit.
/// Automatically retries once at 85% video bitrate if Peak-Constrained VBR overshoots 9.95 MB.
pub fn compress_for_discord(
    input: &Path,
    output: &Path,
    start_secs: f64,
    end_secs: f64,
    mut progress_cb: impl FnMut(f32),
) -> Result<ExportResult, String> {
    let meta = probe_clip(input)?;
    let (start, end) = clamp_trim_range(start_secs, end_secs, meta.duration_secs)?;
    let dur = (end - start).max(0.5);
    let src_fps = (meta.fps_num as f64 / meta.fps_den.max(1) as f64)
        .round()
        .max(1.0) as u32;
    let plan = compute_discord_plan(meta.width, meta.height, src_fps, dur, meta.has_audio);

    let res = transcode_clip(
        input,
        output,
        &meta,
        start,
        end,
        plan.width,
        plan.height,
        plan.target_fps,
        1,
        plan.video_bitrate_bps,
        plan.audio_bitrate_bps,
        &mut progress_cb,
    )?;

    if res.size_bytes > DISCORD_RETRY_THRESHOLD_BYTES {
        let retry_bps = ((plan.video_bitrate_bps as f64 * 0.85) as u32).max(200_000);
        return transcode_clip(
            input,
            output,
            &meta,
            start,
            end,
            plan.width,
            plan.height,
            plan.target_fps,
            1,
            retry_bps,
            plan.audio_bitrate_bps,
            &mut progress_cb,
        );
    }

    Ok(res)
}

fn clamp_trim_range(start: f64, end: f64, total: f64) -> Result<(f64, f64), String> {
    if total <= 0.1 {
        return Err("Clip duration is too short to process".to_string());
    }
    let s = start.clamp(0.0, (total - 0.2).max(0.0));
    let e = end.clamp(s + 0.2, total);
    if e - s < 0.15 {
        return Err("Trim range must be at least 0.2 seconds".to_string());
    }
    Ok((s, e))
}

#[allow(clippy::too_many_arguments)]
fn transcode_clip(
    input: &Path,
    output: &Path,
    meta: &ClipMetadata,
    start_secs: f64,
    end_secs: f64,
    target_w: u32,
    target_h: u32,
    target_fps_num: u32,
    target_fps_den: u32,
    video_bps: u32,
    audio_bps: u32,
    mut progress_cb: impl FnMut(f32),
) -> Result<ExportResult, String> {
    let _mf = MfGuard::init()?;

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create output directory: {e}"))?;
        }
    }

    // MFCreateSinkWriterFromURL infers MP4 container from the .mp4 extension,
    // so our atomic temp file must end in `.mp4`.
    let out_name = output
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("export");
    let tmp_path = output.with_file_name(format!(".{out_name}_{}.tmp.mp4", std::process::id()));
    let _ = fs::remove_file(&tmp_path);

    // Try hardware-accelerated transcode first (NVENC on GTX 1660),
    // falling back cleanly to software MFT if HW init fails.
    let res = run_transcode_pass(
        input,
        &tmp_path,
        meta,
        start_secs,
        end_secs,
        target_w,
        target_h,
        target_fps_num,
        target_fps_den,
        video_bps,
        audio_bps,
        true,
        &mut progress_cb,
    )
    .or_else(|_hw_err| {
        let _ = fs::remove_file(&tmp_path);
        run_transcode_pass(
            input,
            &tmp_path,
            meta,
            start_secs,
            end_secs,
            target_w,
            target_h,
            target_fps_num,
            target_fps_den,
            video_bps,
            audio_bps,
            false,
            &mut progress_cb,
        )
    });

    if let Err(err) = res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if output.exists() {
        let _ = fs::remove_file(output);
    }
    fs::rename(&tmp_path, output).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("Failed to finalize output file: {e}")
    })?;

    let size_bytes = fs::metadata(output).map(|m| m.len()).unwrap_or(0);
    progress_cb(1.0);
    Ok(ExportResult {
        output_path: output.to_path_buf(),
        size_bytes,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_transcode_pass(
    input: &Path,
    tmp_output: &Path,
    meta: &ClipMetadata,
    start_secs: f64,
    end_secs: f64,
    target_w: u32,
    target_h: u32,
    target_fps_num: u32,
    target_fps_den: u32,
    video_bps: u32,
    audio_bps: u32,
    use_hardware: bool,
    progress_cb: &mut impl FnMut(f32),
) -> Result<(), String> {
    let wide_in = to_wide_null(input.as_os_str());
    let wide_out = to_wide_null(tmp_output.as_os_str());
    let hw_flag = if use_hardware { 1u32 } else { 0u32 };
    let out_fps_num = target_fps_num.max(1);
    let out_fps_den = target_fps_den.max(1);
    let src_fps_f64 = meta.fps_num.max(1) as f64 / meta.fps_den.max(1) as f64;
    let target_fps_f64 = out_fps_num as f64 / out_fps_den as f64;
    let decimating = target_fps_f64 + 0.5 < src_fps_f64;
    let frame_dur_hns = ((HNS_PER_SEC * out_fps_den as f64) / out_fps_num as f64)
        .round()
        .max(1.0) as i64;

    unsafe {
        // 1. Source Reader (with advanced video processing enabled for NV12 + BT.709 + high-quality downscale)
        let mut reader_attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut reader_attrs, 2)
            .map_err(|e| format!("MFCreateAttributes(reader) failed: {e}"))?;
        let reader_attrs = reader_attrs.unwrap();
        let _ = reader_attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1);
        let _ = reader_attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, hw_flag);

        let reader = MFCreateSourceReaderFromURL(PCWSTR(wide_in.as_ptr()), &reader_attrs)
            .map_err(|e| format!("Failed to open source clip: {e}"))?;

        let (video_idx, audio_idx) = find_stream_indices(&reader);
        let src_v_idx = video_idx.ok_or_else(|| "No video stream found".to_string())?;
        let use_audio = audio_idx.is_some() && audio_bps > 0;

        reader
            .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
            .map_err(|e| format!("SetStreamSelection(ALL, false) failed: {e}"))?;
        reader
            .SetStreamSelection(src_v_idx, true)
            .map_err(|e| format!("SetStreamSelection(video) failed: {e}"))?;
        if let Some(src_a_idx) = audio_idx.filter(|_| use_audio) {
            reader
                .SetStreamSelection(src_a_idx, true)
                .map_err(|e| format!("SetStreamSelection(audio) failed: {e}"))?;
        }

        // Configure decoded video format: NV12 with explicit BT.709 color space
        // (fall back to minimal NV12 partial type if the decoder rejects color attrs on input)
        let make_src_v_out = |with_color: bool| -> Result<IMFMediaType, String> {
            let mt = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType failed: {e}"))?;
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("SetGUID(video major) failed: {e}"))?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .map_err(|e| format!("SetGUID(NV12) failed: {e}"))?;
            if target_w != meta.width || target_h != meta.height {
                let _ = mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(target_w, target_h));
            }
            if with_color {
                apply_bt709_color_metadata(&mt);
            }
            Ok(mt)
        };
        let src_v_out_bt709 = make_src_v_out(true)?;
        if reader
            .SetCurrentMediaType(src_v_idx, None, &src_v_out_bt709)
            .is_err()
        {
            let src_v_out_plain = make_src_v_out(false)?;
            reader
                .SetCurrentMediaType(src_v_idx, None, &src_v_out_plain)
                .map_err(|e| format!("SetCurrentMediaType(video NV12) failed: {e}"))?;
        }

        let negotiated_v_in = reader
            .GetCurrentMediaType(src_v_idx)
            .map_err(|e| format!("GetCurrentMediaType(video) failed: {e}"))?;
        let (in_w, in_h) = negotiated_v_in
            .GetUINT64(&MF_MT_FRAME_SIZE)
            .map(unpack_u32_pair)
            .unwrap_or((target_w, target_h));

        // Configure decoded audio format: 16-bit PCM
        let audio_sr = if meta.audio_sample_rate == 44_100 {
            44_100
        } else {
            48_000
        };
        let audio_ch = meta.audio_channels.clamp(1, 2);

        if let Some(src_a_idx) = audio_idx.filter(|_| use_audio) {
            let src_a_out =
                MFCreateMediaType().map_err(|e| format!("MFCreateMediaType(audio) failed: {e}"))?;
            src_a_out
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(|e| format!("SetGUID(audio major) failed: {e}"))?;
            src_a_out
                .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                .map_err(|e| format!("SetGUID(PCM) failed: {e}"))?;
            src_a_out
                .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(|e| format!("SetUINT32(PCM bps) failed: {e}"))?;
            src_a_out
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, audio_sr)
                .map_err(|e| format!("SetUINT32(PCM sr) failed: {e}"))?;
            src_a_out
                .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, audio_ch)
                .map_err(|e| format!("SetUINT32(PCM ch) failed: {e}"))?;
            reader
                .SetCurrentMediaType(src_a_idx, None, &src_a_out)
                .map_err(|e| format!("SetCurrentMediaType(audio PCM) failed: {e}"))?;
        }

        // 2. Sink Writer (H.264 + AAC -> MP4)
        let mut sink_attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut sink_attrs, 3)
            .map_err(|e| format!("MFCreateAttributes(sink) failed: {e}"))?;
        let sink_attrs = sink_attrs.unwrap();
        let _ = sink_attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, hw_flag);
        let _ = sink_attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);

        let writer: IMFSinkWriter =
            MFCreateSinkWriterFromURL(PCWSTR(wide_out.as_ptr()), None, &sink_attrs)
                .map_err(|e| format!("MFCreateSinkWriterFromURL failed: {e}"))?;

        // H.264 output stream (High Profile + explicit BT.709 color metadata)
        let out_v = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType(H264) failed: {e}"))?;
        out_v
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("SetGUID(H264 major) failed: {e}"))?;
        out_v
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
            .map_err(|e| format!("SetGUID(H264) failed: {e}"))?;
        out_v
            .SetUINT32(&MF_MT_AVG_BITRATE, video_bps)
            .map_err(|e| format!("SetUINT32(bitrate) failed: {e}"))?;
        out_v
            .SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(target_w, target_h))
            .map_err(|e| format!("SetUINT64(frame size) failed: {e}"))?;
        out_v
            .SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(out_fps_num, out_fps_den))
            .map_err(|e| format!("SetUINT64(fps) failed: {e}"))?;
        apply_bt709_color_metadata(&out_v);
        let _ = out_v.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32);

        let sink_v_idx = writer
            .AddStream(&out_v)
            .map_err(|e| format!("SinkWriter::AddStream(video) failed: {e}"))?;

        // Sink video input type (NV12 matching reader output + explicit BT.709 color metadata)
        let in_v = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType(in NV12) failed: {e}"))?;
        in_v.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("SetGUID(in video major) failed: {e}"))?;
        in_v.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| format!("SetGUID(in NV12) failed: {e}"))?;
        in_v.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(in_w, in_h))
            .map_err(|e| format!("SetUINT64(in size) failed: {e}"))?;
        in_v.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(out_fps_num, out_fps_den))
            .map_err(|e| format!("SetUINT64(in fps) failed: {e}"))?;
        apply_bt709_color_metadata(&in_v);

        writer
            .SetInputMediaType(sink_v_idx, &in_v, None)
            .map_err(|e| format!("SinkWriter::SetInputMediaType(video) failed: {e}"))?;

        // Best-effort encoder tuning via ICodecAPI (Peak-Constrained VBR, B-frames, CABAC,
        // quality-over-speed, and 3-second GOP; ignore unsupported properties per MFT).
        let mut codec_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        if writer
            .GetServiceForStream(
                sink_v_idx,
                &GUID::zeroed(),
                &ICodecAPI::IID,
                &mut codec_ptr,
            )
            .is_ok()
            && !codec_ptr.is_null()
        {
            let codec_api = ICodecAPI::from_raw(codec_ptr);
            let rc_var = VARIANT::from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32);
            let _ = codec_api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &rc_var);

            let mean_bps_var = VARIANT::from(video_bps);
            let _ = codec_api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &mean_bps_var);

            let max_bps_var = VARIANT::from((video_bps as f64 * 1.55) as u32);
            let _ = codec_api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &max_bps_var);

            let bframes_var = VARIANT::from(2u32);
            let _ = codec_api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &bframes_var);

            let cabac_var = VARIANT::from(true);
            let _ = codec_api.SetValue(&CODECAPI_AVEncH264CABACEnable, &cabac_var);

            let qvs_var = VARIANT::from(90u32);
            let _ = codec_api.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &qvs_var);

            let gop_frames = (target_fps_f64.round().max(1.0) as u32) * 3;
            let gop_var = VARIANT::from(gop_frames);
            let _ = codec_api.SetValue(&CODECAPI_AVEncMPVGOPSize, &gop_var);
        }

        // AAC audio stream (optional)
        let sink_a_idx = if use_audio {
            let out_a =
                MFCreateMediaType().map_err(|e| format!("MFCreateMediaType(AAC) failed: {e}"))?;
            out_a
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(|e| format!("SetGUID(AAC major) failed: {e}"))?;
            out_a
                .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
                .map_err(|e| format!("SetGUID(AAC) failed: {e}"))?;
            out_a
                .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(|e| format!("SetUINT32(AAC bps) failed: {e}"))?;
            out_a
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, audio_sr)
                .map_err(|e| format!("SetUINT32(AAC sr) failed: {e}"))?;
            out_a
                .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, audio_ch)
                .map_err(|e| format!("SetUINT32(AAC ch) failed: {e}"))?;
            out_a
                .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, audio_bps / 8)
                .map_err(|e| format!("SetUINT32(AAC avg bytes) failed: {e}"))?;

            let idx = writer
                .AddStream(&out_a)
                .map_err(|e| format!("SinkWriter::AddStream(audio) failed: {e}"))?;

            let block_align = audio_ch * 2;
            let in_a = MFCreateMediaType()
                .map_err(|e| format!("MFCreateMediaType(in PCM) failed: {e}"))?;
            in_a.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(|e| format!("SetGUID(in PCM major) failed: {e}"))?;
            in_a.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                .map_err(|e| format!("SetGUID(in PCM) failed: {e}"))?;
            in_a.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(|e| format!("SetUINT32(in PCM bps) failed: {e}"))?;
            in_a.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, audio_sr)
                .map_err(|e| format!("SetUINT32(in PCM sr) failed: {e}"))?;
            in_a.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, audio_ch)
                .map_err(|e| format!("SetUINT32(in PCM ch) failed: {e}"))?;
            in_a.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align)
                .map_err(|e| format!("SetUINT32(in PCM block align) failed: {e}"))?;
            in_a.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, audio_sr * block_align)
                .map_err(|e| format!("SetUINT32(in PCM avg bytes) failed: {e}"))?;

            writer
                .SetInputMediaType(idx, &in_a, None)
                .map_err(|e| format!("SinkWriter::SetInputMediaType(audio) failed: {e}"))?;
            Some(idx)
        } else {
            None
        };

        writer
            .BeginWriting()
            .map_err(|e| format!("SinkWriter::BeginWriting failed: {e}"))?;

        // 3. Seek & pump samples within [start_hns..end_hns]
        let start_hns = (start_secs * HNS_PER_SEC).round() as i64;
        let end_hns = (end_secs * HNS_PER_SEC).round() as i64;
        let span_hns = (end_hns - start_hns).max(1) as f32;

        if start_hns > 0 {
            let seek_prop = PROPVARIANT::from(start_hns);
            let _ = reader.SetCurrentPosition(&GUID::zeroed(), &seek_prop);
        }

        let mut video_done = false;
        let mut audio_done = sink_a_idx.is_none();
        let mut video_written = 0u64;
        let mut last_progress = 0.0f32;

        while !(video_done && audio_done) {
            let mut actual_idx = 0u32;
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample: Option<IMFSample> = None;

            reader
                .ReadSample(
                    MF_SOURCE_READER_ANY_STREAM.0 as u32,
                    0,
                    Some(&mut actual_idx),
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample),
                )
                .map_err(|e| format!("ReadSample failed during transcode: {e}"))?;

            let is_eof = (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0;
            let is_tick = (flags & MF_SOURCE_READERF_STREAMTICK.0 as u32) != 0;

            if actual_idx == src_v_idx {
                if is_eof {
                    video_done = true;
                    continue;
                }
                if is_tick {
                    continue;
                }
                if let Some(s) = sample {
                    if ts < start_hns {
                        continue;
                    }
                    if ts > end_hns {
                        video_done = true;
                        continue;
                    }
                    let rebased = (ts - start_hns).max(0);
                    if decimating {
                        let next_keep_ts = (video_written as i64) * frame_dur_hns;
                        // Small jitter tolerance (1/8 frame) prevents dropping on-time frames due to rounding.
                        if rebased + (frame_dur_hns / 8) < next_keep_ts {
                            continue;
                        }
                        s.SetSampleTime(next_keep_ts)
                            .map_err(|e| format!("SetSampleTime(video) failed: {e}"))?;
                        let _ = s.SetSampleDuration(frame_dur_hns);
                    } else {
                        s.SetSampleTime(rebased)
                            .map_err(|e| format!("SetSampleTime(video) failed: {e}"))?;
                    }
                    writer
                        .WriteSample(sink_v_idx, &s)
                        .map_err(|e| format!("WriteSample(video) failed: {e}"))?;
                    video_written += 1;

                    let p = ((ts - start_hns) as f32 / span_hns).clamp(0.0, 0.99);
                    if p - last_progress >= 0.02 {
                        last_progress = p;
                        progress_cb(p);
                    }
                }
            } else if Some(actual_idx) == audio_idx {
                if let Some(dst_a_idx) = sink_a_idx {
                    if is_eof {
                        audio_done = true;
                        continue;
                    }
                    if is_tick {
                        continue;
                    }
                    if let Some(s) = sample {
                        let dur = s.GetSampleDuration().unwrap_or(0);
                        if ts + dur <= start_hns {
                            continue;
                        }
                        if ts > end_hns {
                            audio_done = true;
                            continue;
                        }
                        let rebased = (ts - start_hns).max(0);
                        s.SetSampleTime(rebased)
                            .map_err(|e| format!("SetSampleTime(audio) failed: {e}"))?;
                        writer
                            .WriteSample(dst_a_idx, &s)
                            .map_err(|e| format!("WriteSample(audio) failed: {e}"))?;
                    }
                }
            }
        }

        if video_written == 0 {
            return Err("No video frames were written in the selected range".to_string());
        }

        writer
            .Finalize()
            .map_err(|e| format!("SinkWriter::Finalize failed: {e}"))?;
        Ok(())
    }
}

pub fn format_mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

pub fn format_duration(secs: f64) -> String {
    let total = secs.max(0.0);
    if total >= 60.0 {
        let mins = (total / 60.0).floor() as u32;
        let rem = total - (mins as f64 * 60.0);
        format!("{mins}:{rem:04.1}")
    } else {
        format!("{total:.1}s")
    }
}

/// Formats seconds as `MM:SS.d` (e.g. `00:12.4`) for the live preview overlay.
pub fn format_timestamp(secs: f64) -> String {
    let total = secs.max(0.0);
    let mins = (total / 60.0).floor() as u32;
    let rem = total - (mins as f64 * 60.0);
    format!("{mins:02}:{rem:04.1}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discord_plan_stays_under_10mb_across_durations() {
        // 5s: high bitrate (>= 4.5 Mbps) -> 1920x1080 @ 60fps
        let p5 = compute_discord_plan(1920, 1080, 60, 5.0, true);
        assert!(p5.projected_size_bytes < DISCORD_LIMIT_BYTES);
        assert_eq!((p5.width, p5.height, p5.target_fps), (1920, 1080, 60));
        assert_eq!(p5.audio_bitrate_bps, 128_000);

        // 20s: medium bitrate (2.6–4.5 Mbps) -> 1920x1080 @ 30fps
        let p20 = compute_discord_plan(1920, 1080, 60, 20.0, true);
        assert!(p20.projected_size_bytes < DISCORD_LIMIT_BYTES);
        assert_eq!((p20.width, p20.height, p20.target_fps), (1920, 1080, 30));
        assert_eq!(p20.audio_bitrate_bps, 128_000);

        // 30s: ~2.47 Mbps (1.1–2.6 Mbps) -> 1280x720 @ 30fps (high BPP, sharp text & clean chroma)
        let p30 = compute_discord_plan(1920, 1080, 60, 30.0, true);
        assert!(p30.projected_size_bytes < DISCORD_LIMIT_BYTES);
        assert_eq!((p30.width, p30.height, p30.target_fps), (1280, 720, 30));
        assert_eq!(p30.audio_bitrate_bps, 96_000);

        // 75s: < 1.1 Mbps -> 960x540 @ 30fps
        let p75 = compute_discord_plan(1920, 1080, 60, 75.0, true);
        assert!(p75.projected_size_bytes < DISCORD_LIMIT_BYTES);
        assert_eq!((p75.width, p75.height, p75.target_fps), (960, 540, 30));
        assert_eq!(p75.audio_bitrate_bps, 96_000);

        for plan in [&p5, &p20, &p30, &p75] {
            assert_eq!(plan.width % 2, 0);
            assert_eq!(plan.height % 2, 0);
        }

        // Silent clip (no audio) gets 0 audio bitrate
        let silent = compute_discord_plan(1920, 1080, 60, 30.0, false);
        assert_eq!(silent.audio_bitrate_bps, 0);
        assert!(silent.projected_size_bytes < DISCORD_LIMIT_BYTES);
    }

    #[test]
    fn sanitize_and_derive_edit_output_path() {
        assert_eq!(sanitize_filename_stem("genji_5k"), "genji_5k");
        assert_eq!(sanitize_filename_stem("genji_5k.MP4"), "genji_5k");
        assert_eq!(sanitize_filename_stem("  my:clip/5k?*\"<>|.mp4  "), "my_clip_5k______");
        assert_eq!(sanitize_filename_stem("最強ゲンジ5K.mp4"), "最強ゲンジ5K");
        assert_eq!(sanitize_filename_stem("   ...  "), "");

        let tmp_dir = std::env::temp_dir().join(format!("kropp_edit_path_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        let edit_dir = tmp_dir.join("Edit");
        fs::create_dir_all(&edit_dir).unwrap();

        let input = Path::new(r"D:\Clips\kripp_20261210_013122.mp4");

        // Unchanged stem -> appends default suffix (_trim / _discord)
        assert_eq!(
            derive_edit_output_path(input, &edit_dir, "kripp_20261210_013122", "_discord"),
            edit_dir.join("kripp_20261210_013122_discord.mp4")
        );
        assert_eq!(
            derive_edit_output_path(input, &edit_dir, "", "_trim"),
            edit_dir.join("kripp_20261210_013122_trim.mp4")
        );

        // Custom name -> uses custom name directly
        let custom1 = derive_edit_output_path(input, &edit_dir, "genji_5k.mp4", "_discord");
        assert_eq!(custom1, edit_dir.join("genji_5k.mp4"));

        // Collision avoidance -> _2, _3
        fs::write(&custom1, b"x").unwrap();
        let custom2 = derive_edit_output_path(input, &edit_dir, "genji_5k", "_discord");
        assert_eq!(custom2, edit_dir.join("genji_5k_2.mp4"));
        fs::write(&custom2, b"x").unwrap();
        let custom3 = derive_edit_output_path(input, &edit_dir, "genji_5k", "_discord");
        assert_eq!(custom3, edit_dir.join("genji_5k_3.mp4"));

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn e2e_mf_probe_preview_trim_and_discord_on_sample_clip() {
        let sample = Path::new(r"D:\Clips\kripp_20261210_013122.mp4");
        if !sample.exists() {
            // Guarded so CI/other machines without D:\Clips still pass.
            return;
        }

        // 1. Probe
        let meta = probe_clip(sample).expect("probe_clip should succeed on real clip");
        assert!(meta.duration_secs > 5.0, "duration={}", meta.duration_secs);
        assert!(meta.width >= 320 && meta.height >= 240);

        // 2. Decode preview frame
        let frame = decode_preview_frame(sample, 2.0, 384, 216)
            .expect("decode_preview_frame should succeed");
        assert!(frame.width > 0 && frame.width <= 384);
        assert!(frame.height > 0 && frame.height <= 216);
        assert_eq!(frame.rgba.len(), frame.width * frame.height * 4);

        let tmp_dir = std::env::temp_dir().join(format!("kropp_mf_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        // 3. Trim 3s segment
        let trim_out = tmp_dir.join("sample_trim.mp4");
        let trim_res = trim_clip(sample, &trim_out, 1.0, 4.0, |_| {})
            .expect("trim_clip should succeed");
        assert!(trim_res.output_path.exists());
        assert!(trim_res.size_bytes > 50_000, "trim output too small");
        let trim_meta = probe_clip(&trim_out).expect("trimmed MP4 should be valid & probeable");
        assert!(
            (trim_meta.duration_secs - 3.0).abs() < 1.0,
            "trimmed duration={}s",
            trim_meta.duration_secs
        );

        // 4. Discord (<10 MB) on full clip (or up to 30s)
        let discord_out = tmp_dir.join("sample_discord.mp4");
        let end = meta.duration_secs.min(30.0);
        let discord_res = compress_for_discord(sample, &discord_out, 0.0, end, |_| {})
            .expect("compress_for_discord should succeed");
        assert!(discord_res.output_path.exists());
        assert!(discord_res.size_bytes > 50_000, "discord output too small");
        assert!(
            discord_res.size_bytes < DISCORD_LIMIT_BYTES,
            "Discord output {} bytes exceeded 10 MB limit!",
            discord_res.size_bytes
        );
        let discord_meta =
            probe_clip(&discord_out).expect("Discord MP4 should be valid & probeable");
        assert!(discord_meta.duration_secs > 1.0);
        assert!(discord_meta.width > 0 && discord_meta.height > 0);

        // 5. Decode a frame from the Discord-compressed output and verify non-blank & valid
        let discord_frame = decode_preview_frame(&discord_out, 2.0, 384, 216)
            .expect("decode_preview_frame on Discord output should succeed");
        assert!(discord_frame.width > 0 && discord_frame.width <= 384);
        assert!(discord_frame.height > 0 && discord_frame.height <= 216);
        assert_eq!(
            discord_frame.rgba.len(),
            discord_frame.width * discord_frame.height * 4
        );
        let first_rgb = &discord_frame.rgba[0..3];
        let has_variance = discord_frame
            .rgba
            .chunks_exact(4)
            .any(|px| px[0] != first_rgb[0] || px[1] != first_rgb[1] || px[2] != first_rgb[2]);
        assert!(has_variance, "Discord decoded frame appears blank/uniform");

        // Verify no severe color shift between source and Discord-compressed frame at t=2.0s.
        let mean_rgb = |rgba: &[u8]| -> (f64, f64, f64) {
            let n = (rgba.len() / 4).max(1) as f64;
            let (mut r, mut g, mut b) = (0u64, 0u64, 0u64);
            for px in rgba.chunks_exact(4) {
                r += px[0] as u64;
                g += px[1] as u64;
                b += px[2] as u64;
            }
            (r as f64 / n, g as f64 / n, b as f64 / n)
        };
        let orig_rgb = mean_rgb(&frame.rgba);
        let disc_rgb = mean_rgb(&discord_frame.rgba);
        let max_channel_drift = (orig_rgb.0 - disc_rgb.0)
            .abs()
            .max((orig_rgb.1 - disc_rgb.1).abs())
            .max((orig_rgb.2 - disc_rgb.2).abs());
        assert!(
            max_channel_drift < 15.0,
            "Severe RGB color shift detected! orig={orig_rgb:?}, discord={disc_rgb:?} (drift={max_channel_drift:.1})"
        );

        println!(
            "[E2E] orig={}x{} {:.1}s | trim={:.2} MB ({:.1}s) | discord={:.2} MB ({:.1}s, {}x{} @ {}/{}fps) | rgb_drift={:.1}",
            meta.width,
            meta.height,
            meta.duration_secs,
            trim_res.size_bytes as f64 / (1024.0 * 1024.0),
            trim_meta.duration_secs,
            discord_res.size_bytes as f64 / (1024.0 * 1024.0),
            discord_meta.duration_secs,
            discord_meta.width,
            discord_meta.height,
            discord_meta.fps_num,
            discord_meta.fps_den,
            max_channel_drift,
        );

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
