use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::{Interface, GUID, PCWSTR, PROPVARIANT};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFAttributes, IMFMediaType, IMFSample, IMFSourceReader, MFCreateAttributes,
    MFCreateMediaType, MFCreateSourceReaderFromURL, MFMediaType_Video, MFShutdown, MFStartup,
    MFVideoFormat_RGB32, MFSTARTUP_NOSOCKET, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_PD_DURATION, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_STREAMTICK, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READER_MEDIASOURCE, MF_VERSION,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

pub const PREVIEW_MAX_W: u32 = 640;
pub const PREVIEW_MAX_H: u32 = 360;
pub const FILMSTRIP_COUNT: usize = 8;
pub const FILMSTRIP_W: u32 = 128;
pub const FILMSTRIP_H: u32 = 72;

const HNS_PER_SEC: f64 = 10_000_000.0;
const SEEK_TOLERANCE_HNS: i64 = 50_000; // 5 ms
const MAX_SEEK_READ_STEPS: usize = 90;
const MAX_FRAME_WAIT_SECS: f64 = 0.1;
const MIN_PREVIEW_FRAME_INTERVAL: f64 = 0.028; // ~30 fps preview cap
const PLAYBACK_STALL_REANCHOR_SECS: f64 = 0.25;

#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
    pub timestamp_secs: f64,
}

#[derive(Debug, Clone)]
pub enum PlayerCmd {
    Open {
        path: PathBuf,
        max_w: u32,
        max_h: u32,
    },
    Seek(f64),
    SetPlaying {
        playing: bool,
        loop_start: f64,
        loop_end: f64,
    },
    UpdateLoopRange {
        loop_start: f64,
        loop_end: f64,
    },
    Close,
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum PlayerEvent {
    FilmstripThumb {
        path: PathBuf,
        index: usize,
        total: usize,
        frame: DecodedFrame,
    },
    Error {
        path: PathBuf,
        message: String,
    },
}

type LatestFrameSlot = Arc<Mutex<Option<(PathBuf, DecodedFrame)>>>;

pub struct ClipPlayer {
    cmd_tx: Sender<PlayerCmd>,
    event_rx: Receiver<PlayerEvent>,
    latest_frame: LatestFrameSlot,
    playing_flag: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl ClipPlayer {
    pub fn spawn(repaint_cb: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let latest_frame: LatestFrameSlot = Arc::new(Mutex::new(None));
        let playing_flag = Arc::new(AtomicBool::new(false));

        let slot_bg = latest_frame.clone();
        let playing_bg = playing_flag.clone();
        let join_handle = thread::Builder::new()
            .name("kropp-player".to_string())
            .spawn(move || player_loop(cmd_rx, event_tx, slot_bg, playing_bg, repaint_cb))
            .ok();

        Self {
            cmd_tx,
            event_rx,
            latest_frame,
            playing_flag,
            join_handle,
        }
    }

    pub fn open(&self, path: PathBuf, max_w: u32, max_h: u32) {
        self.playing_flag.store(false, Ordering::Release);
        if let Ok(mut slot) = self.latest_frame.lock() {
            *slot = None;
        }
        let _ = self.cmd_tx.send(PlayerCmd::Open { path, max_w, max_h });
    }

    pub fn seek(&self, time_secs: f64) {
        let _ = self.cmd_tx.send(PlayerCmd::Seek(time_secs));
    }

    pub fn set_playing(&self, playing: bool, loop_start: f64, loop_end: f64) {
        self.playing_flag.store(playing, Ordering::Release);
        if !playing {
            if let Ok(mut slot) = self.latest_frame.lock() {
                *slot = None;
            }
        }
        let _ = self.cmd_tx.send(PlayerCmd::SetPlaying {
            playing,
            loop_start,
            loop_end,
        });
    }

    pub fn update_loop_range(&self, loop_start: f64, loop_end: f64) {
        let _ = self.cmd_tx.send(PlayerCmd::UpdateLoopRange {
            loop_start,
            loop_end,
        });
    }

    pub fn close(&self) {
        self.playing_flag.store(false, Ordering::Release);
        if let Ok(mut slot) = self.latest_frame.lock() {
            *slot = None;
        }
        let _ = self.cmd_tx.send(PlayerCmd::Close);
    }

    pub fn take_latest_frame(&self) -> Option<(PathBuf, DecodedFrame)> {
        self.latest_frame.lock().ok().and_then(|mut slot| slot.take())
    }

    pub fn try_recv(&self) -> Option<PlayerEvent> {
        self.event_rx.try_recv().ok()
    }
}

impl Drop for ClipPlayer {
    fn drop(&mut self) {
        self.playing_flag.store(false, Ordering::Release);
        let _ = self.cmd_tx.send(PlayerCmd::Shutdown);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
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

struct ActiveClip {
    path: PathBuf,
    reader: IMFSourceReader,
    duration_secs: f64,
    max_w: u32,
    max_h: u32,
    playing: bool,
    loop_start: f64,
    loop_end: f64,
    last_pts: f64,
    last_emitted_pts: Option<f64>,
    pending_sample: Option<(IMFSample, f64)>,
    playback_origin_wall: Instant,
    playback_origin_pts: f64,
    filmstrip_cancel: Arc<AtomicBool>,
    _mf: MfGuard,
}

impl Drop for ActiveClip {
    fn drop(&mut self) {
        self.filmstrip_cancel.store(true, Ordering::Relaxed);
    }
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

fn unpack_u32_pair(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
}

fn open_rgb32_reader_with_hw(
    path: &Path,
    enable_hw: bool,
) -> Result<(IMFSourceReader, f64), String> {
    let wide = to_wide_null(path.as_os_str());
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 2)
            .map_err(|e| format!("MFCreateAttributes failed: {e}"))?;
        let attrs = attrs.ok_or_else(|| "MFCreateAttributes returned None".to_string())?;
        attrs
            .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
            .map_err(|e| format!("Failed to enable video processing: {e}"))?;
        let _ = attrs.SetUINT32(
            &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
            if enable_hw { 1 } else { 0 },
        );

        let reader = MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), &attrs)
            .map_err(|e| format!("Failed to open clip: {e}"))?;

        let duration_secs = reader
            .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
            .ok()
            .and_then(|prop| u64::try_from(&prop).ok())
            .map(|hns| hns as f64 / HNS_PER_SEC)
            .unwrap_or(0.0);

        reader
            .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
            .map_err(|e| format!("SetStreamSelection(ALL, false) failed: {e}"))?;
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)
            .map_err(|e| format!("SetStreamSelection(VIDEO, true) failed: {e}"))?;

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

        Ok((reader, duration_secs))
    }
}

fn open_rgb32_reader(path: &Path) -> Result<(IMFSourceReader, f64), String> {
    open_rgb32_reader_with_hw(path, true).or_else(|_| open_rgb32_reader_with_hw(path, false))
}

fn extract_rgb32_frame(
    reader: &IMFSourceReader,
    sample: &IMFSample,
    timestamp_secs: f64,
    max_w: u32,
    max_h: u32,
) -> Result<DecodedFrame, String> {
    unsafe {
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

        let scale = (max_w.max(1) as f64 / src_w as f64)
            .min(max_h.max(1) as f64 / src_h as f64)
            .min(1.0);
        let dst_w = ((src_w as f64 * scale).round() as usize).max(1);
        let dst_h = ((src_h as f64 * scale).round() as usize).max(1);
        let src_w_usize = src_w as usize;
        let src_h_usize = src_h as usize;

        // Prefer IMF2DBuffer::Lock2D when available for exact scanline0 + signed pitch.
        if let Ok(buf0) = sample.GetBufferByIndex(0) {
            if let Ok(buf2d) = buf0.cast::<IMF2DBuffer>() {
                let mut scanline0: *mut u8 = std::ptr::null_mut();
                let mut pitch: i32 = 0;
                if buf2d.Lock2D(&mut scanline0, &mut pitch).is_ok() {
                    let result = if !scanline0.is_null()
                        && (pitch.unsigned_abs() as usize) >= src_w_usize * 4
                    {
                        let mut rgba = vec![0u8; dst_w * dst_h * 4];
                        let pitch_isize = pitch as isize;
                        for dy in 0..dst_h {
                            let sy = (dy * src_h_usize) / dst_h;
                            let row_ptr = scanline0.offset(sy as isize * pitch_isize);
                            let row = std::slice::from_raw_parts(row_ptr, src_w_usize * 4);
                            let dst_row = &mut rgba[dy * dst_w * 4..(dy + 1) * dst_w * 4];
                            for dx in 0..dst_w {
                                let sx = (dx * src_w_usize) / dst_w;
                                let si = sx * 4;
                                let di = dx * 4;
                                dst_row[di] = row[si + 2];
                                dst_row[di + 1] = row[si + 1];
                                dst_row[di + 2] = row[si];
                                dst_row[di + 3] = 255;
                            }
                        }
                        Some(DecodedFrame {
                            width: dst_w,
                            height: dst_h,
                            rgba,
                            timestamp_secs,
                        })
                    } else {
                        None
                    };
                    let _ = buf2d.Unlock2D();
                    if let Some(frame) = result {
                        return Ok(frame);
                    }
                }
            }
        }

        // Fallback: ConvertToContiguousBuffer + MF_MT_DEFAULT_STRIDE.
        let default_stride = cur_mt
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|v| v as i32)
            .unwrap_or((src_w * 4) as i32);
        let bottom_up = default_stride < 0;
        let min_row_bytes = src_w_usize * 4;
        let mut stride = (default_stride.unsigned_abs() as usize).max(min_row_bytes);

        let buffer = sample
            .ConvertToContiguousBuffer()
            .map_err(|e| format!("ConvertToContiguousBuffer failed: {e}"))?;

        let mut data_ptr = std::ptr::null_mut();
        let mut max_len = 0u32;
        let mut cur_len = 0u32;
        buffer
            .Lock(&mut data_ptr, Some(&mut max_len), Some(&mut cur_len))
            .map_err(|e| format!("IMFMediaBuffer::Lock failed: {e}"))?;

        let result = (|| -> Result<DecodedFrame, String> {
            let len = cur_len as usize;
            if stride.saturating_mul(src_h_usize) > len {
                if min_row_bytes.saturating_mul(src_h_usize) <= len {
                    stride = min_row_bytes;
                } else {
                    return Err(format!(
                        "Decoded frame buffer too short ({len} bytes for {src_w}x{src_h} stride {stride})"
                    ));
                }
            }

            let slice = std::slice::from_raw_parts(data_ptr, len);
            let mut rgba = vec![0u8; dst_w * dst_h * 4];

            for dy in 0..dst_h {
                let sy_top = (dy * src_h_usize) / dst_h;
                let sy = if bottom_up {
                    src_h_usize - 1 - sy_top
                } else {
                    sy_top
                };
                let row_start = sy * stride;
                let row = &slice[row_start..row_start + min_row_bytes];
                let dst_row = &mut rgba[dy * dst_w * 4..(dy + 1) * dst_w * 4];

                for dx in 0..dst_w {
                    let sx = (dx * src_w_usize) / dst_w;
                    let si = sx * 4;
                    let di = dx * 4;
                    dst_row[di] = row[si + 2];
                    dst_row[di + 1] = row[si + 1];
                    dst_row[di + 2] = row[si];
                    dst_row[di + 3] = 255;
                }
            }

            Ok(DecodedFrame {
                width: dst_w,
                height: dst_h,
                rgba,
                timestamp_secs,
            })
        })();

        let _ = buffer.Unlock();
        result
    }
}

enum SeekOutcome {
    Frame(DecodedFrame),
    Interrupted,
}

fn seek_and_decode(
    reader: &IMFSourceReader,
    target_secs: f64,
    max_w: u32,
    max_h: u32,
    mut should_abort: impl FnMut() -> bool,
) -> Result<SeekOutcome, String> {
    if should_abort() {
        return Ok(SeekOutcome::Interrupted);
    }
    let target_hns = (target_secs.max(0.0) * HNS_PER_SEC).round() as i64;
    unsafe {
        let seek_prop = PROPVARIANT::from(target_hns);
        let _ = reader.SetCurrentPosition(&GUID::zeroed(), &seek_prop);

        let mut chosen: Option<(IMFSample, i64)> = None;
        for _ in 0..MAX_SEEK_READ_STEPS {
            if should_abort() {
                return Ok(SeekOutcome::Interrupted);
            }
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
                chosen = Some((s, ts));
                if ts + SEEK_TOLERANCE_HNS >= target_hns {
                    break;
                }
            }
        }

        if should_abort() {
            return Ok(SeekOutcome::Interrupted);
        }

        let (sample, ts) = chosen.ok_or_else(|| "No video frame decoded".to_string())?;
        let ts_secs = (ts as f64 / HNS_PER_SEC).max(0.0);
        let frame = extract_rgb32_frame(reader, &sample, ts_secs, max_w, max_h)?;
        Ok(SeekOutcome::Frame(frame))
    }
}

enum NextSample {
    Sample(IMFSample, f64),
    Eof,
}

fn read_next_sample(reader: &IMFSourceReader) -> Result<NextSample, String> {
    unsafe {
        for _ in 0..32 {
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
                return Ok(NextSample::Eof);
            }
            if (flags & MF_SOURCE_READERF_STREAMTICK.0 as u32) != 0 {
                continue;
            }
            if let Some(s) = sample {
                let ts_secs = (ts as f64 / HNS_PER_SEC).max(0.0);
                return Ok(NextSample::Sample(s, ts_secs));
            }
        }
        Ok(NextSample::Eof)
    }
}

fn spawn_filmstrip_worker(
    path: PathBuf,
    duration_secs: f64,
    cancel: Arc<AtomicBool>,
    event_tx: Sender<PlayerEvent>,
    repaint_cb: Arc<dyn Fn() + Send + Sync>,
) {
    let _ = thread::Builder::new()
        .name("kropp-filmstrip".to_string())
        .spawn(move || {
            let Ok(_mf) = MfGuard::init() else {
                return;
            };
            let Ok((reader, probed_dur)) = open_rgb32_reader(&path) else {
                return;
            };
            let dur = if duration_secs > 0.05 {
                duration_secs
            } else {
                probed_dur
            };
            let max_t = (dur - 0.05).max(0.0);

            for i in 0..FILMSTRIP_COUNT {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let t = if dur > 0.05 {
                    ((i as f64 + 0.5) / FILMSTRIP_COUNT as f64 * dur).clamp(0.0, max_t)
                } else {
                    0.0
                };
                if let Ok(SeekOutcome::Frame(frame)) =
                    seek_and_decode(&reader, t, FILMSTRIP_W, FILMSTRIP_H, || {
                        cancel.load(Ordering::Relaxed)
                    })
                {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let _ = event_tx.send(PlayerEvent::FilmstripThumb {
                        path: path.clone(),
                        index: i,
                        total: FILMSTRIP_COUNT,
                        frame,
                    });
                    repaint_cb();
                }
            }
        });
}

/// Coalesces rapid `Seek`, `UpdateLoopRange`, and `SetPlaying` commands in `queue`
/// so timeline dragging and rapid play/pause toggles never build up lag or fight each other.
fn coalesce_commands(queue: &mut VecDeque<PlayerCmd>) -> Vec<PlayerCmd> {
    let mut out: Vec<PlayerCmd> = Vec::with_capacity(queue.len());
    while let Some(cmd) = queue.pop_front() {
        match cmd {
            PlayerCmd::Shutdown => {
                out.clear();
                out.push(PlayerCmd::Shutdown);
                return out;
            }
            PlayerCmd::Close => {
                out.clear();
                out.push(PlayerCmd::Close);
            }
            PlayerCmd::Open { .. } => {
                out.clear();
                out.push(cmd);
            }
            PlayerCmd::Seek(t) => {
                out.retain(|c| !matches!(c, PlayerCmd::Seek(_)));
                out.push(PlayerCmd::Seek(t));
            }
            PlayerCmd::UpdateLoopRange {
                loop_start,
                loop_end,
            } => {
                out.retain(|c| !matches!(c, PlayerCmd::UpdateLoopRange { .. }));
                out.push(PlayerCmd::UpdateLoopRange {
                    loop_start,
                    loop_end,
                });
            }
            PlayerCmd::SetPlaying { .. } => {
                out.retain(|c| !matches!(c, PlayerCmd::SetPlaying { .. }));
                out.push(cmd);
            }
        }
    }
    out
}

fn publish_frame(
    latest_frame: &LatestFrameSlot,
    path: &Path,
    frame: DecodedFrame,
    repaint_cb: &Arc<dyn Fn() + Send + Sync>,
) {
    if let Ok(mut slot) = latest_frame.lock() {
        *slot = Some((path.to_path_buf(), frame));
    }
    repaint_cb();
}

fn player_loop(
    cmd_rx: Receiver<PlayerCmd>,
    event_tx: Sender<PlayerEvent>,
    latest_frame: LatestFrameSlot,
    playing_flag: Arc<AtomicBool>,
    repaint_cb: Arc<dyn Fn() + Send + Sync>,
) {
    let mut active: Option<ActiveClip> = None;
    let mut pending: VecDeque<PlayerCmd> = VecDeque::new();

    loop {
        // 1. Drain any immediately available commands.
        while let Ok(cmd) = cmd_rx.try_recv() {
            pending.push_back(cmd);
        }

        // If idle (no active clip or paused) and no pending commands, block at 0% CPU.
        let is_playing = active.as_ref().is_some_and(|a| a.playing);
        if pending.is_empty() && !is_playing {
            match cmd_rx.recv() {
                Ok(cmd) => {
                    pending.push_back(cmd);
                    while let Ok(more) = cmd_rx.try_recv() {
                        pending.push_back(more);
                    }
                }
                Err(_) => break,
            }
        }

        // 2. Process coalesced commands.
        let mut batch = VecDeque::from(coalesce_commands(&mut pending));
        while let Some(cmd) = batch.pop_front() {
            match cmd {
                PlayerCmd::Shutdown => {
                    drop(active);
                    return;
                }
                PlayerCmd::Close => {
                    active = None;
                }
                PlayerCmd::Open { path, max_w, max_h } => {
                    // Drop previous clip first so its filmstrip thread cancels and MF handle closes.
                    active = None;
                    match MfGuard::init().and_then(|mf| {
                        open_rgb32_reader(&path).map(|(reader, dur)| (mf, reader, dur))
                    }) {
                        Ok((mf, reader, duration_secs)) => {
                            let cancel = Arc::new(AtomicBool::new(false));
                            let mut clip = ActiveClip {
                                path: path.clone(),
                                reader,
                                duration_secs,
                                max_w,
                                max_h,
                                playing: false,
                                loop_start: 0.0,
                                loop_end: duration_secs.max(0.2),
                                last_pts: 0.0,
                                last_emitted_pts: None,
                                pending_sample: None,
                                playback_origin_wall: Instant::now(),
                                playback_origin_pts: 0.0,
                                filmstrip_cancel: cancel.clone(),
                                _mf: mf,
                            };

                            // Decode & emit the very first frame immediately (<100ms).
                            let mut interrupted = false;
                            match seek_and_decode(&clip.reader, 0.0, clip.max_w, clip.max_h, || {
                                if let Ok(next_cmd) = cmd_rx.try_recv() {
                                    pending.push_back(next_cmd);
                                    true
                                } else {
                                    false
                                }
                            }) {
                                Ok(SeekOutcome::Frame(frame)) => {
                                    clip.last_pts = frame.timestamp_secs;
                                    clip.last_emitted_pts = Some(frame.timestamp_secs);
                                    publish_frame(&latest_frame, &path, frame, &repaint_cb);
                                }
                                Ok(SeekOutcome::Interrupted) => {
                                    interrupted = true;
                                }
                                Err(err) => {
                                    let _ = event_tx.send(PlayerEvent::Error {
                                        path: path.clone(),
                                        message: err,
                                    });
                                    repaint_cb();
                                }
                            }

                            // Kick off background filmstrip thumbnail extraction.
                            spawn_filmstrip_worker(
                                path,
                                duration_secs,
                                cancel,
                                event_tx.clone(),
                                repaint_cb.clone(),
                            );

                            active = Some(clip);
                            if interrupted {
                                while let Some(rem) = batch.pop_back() {
                                    pending.push_front(rem);
                                }
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = event_tx.send(PlayerEvent::Error {
                                path,
                                message: err,
                            });
                            repaint_cb();
                        }
                    }
                }
                PlayerCmd::Seek(target_secs) => {
                    if let Some(clip) = active.as_mut() {
                        clip.pending_sample = None;
                        let clamped = if clip.duration_secs > 0.05 {
                            target_secs.clamp(0.0, (clip.duration_secs - 0.02).max(0.0))
                        } else {
                            target_secs.max(0.0)
                        };
                        match seek_and_decode(
                            &clip.reader,
                            clamped,
                            clip.max_w,
                            clip.max_h,
                            || {
                                if let Ok(next_cmd) = cmd_rx.try_recv() {
                                    pending.push_back(next_cmd);
                                    true
                                } else {
                                    false
                                }
                            },
                        ) {
                            Ok(SeekOutcome::Frame(frame)) => {
                                clip.last_pts = frame.timestamp_secs;
                                clip.last_emitted_pts = Some(frame.timestamp_secs);
                                clip.playback_origin_wall = Instant::now();
                                clip.playback_origin_pts = frame.timestamp_secs;
                                publish_frame(&latest_frame, &clip.path, frame, &repaint_cb);
                            }
                            Ok(SeekOutcome::Interrupted) => {
                                while let Some(rem) = batch.pop_back() {
                                    pending.push_front(rem);
                                }
                                break;
                            }
                            Err(err) => {
                                let _ = event_tx.send(PlayerEvent::Error {
                                    path: clip.path.clone(),
                                    message: err,
                                });
                                repaint_cb();
                            }
                        }
                    }
                }
                PlayerCmd::SetPlaying {
                    playing,
                    loop_start,
                    loop_end,
                } => {
                    if let Some(clip) = active.as_mut() {
                        clip.loop_start = loop_start.max(0.0);
                        clip.loop_end = loop_end.max(clip.loop_start + 0.1);
                        clip.playing = playing && playing_flag.load(Ordering::Acquire);
                        if clip.playing {
                            if clip.last_pts < clip.loop_start - 0.05
                                || clip.last_pts >= clip.loop_end - 0.05
                            {
                                clip.pending_sample = None;
                                match seek_and_decode(
                                    &clip.reader,
                                    clip.loop_start,
                                    clip.max_w,
                                    clip.max_h,
                                    || {
                                        if !playing_flag.load(Ordering::Acquire) {
                                            return true;
                                        }
                                        if let Ok(next_cmd) = cmd_rx.try_recv() {
                                            pending.push_back(next_cmd);
                                            true
                                        } else {
                                            false
                                        }
                                    },
                                ) {
                                    Ok(SeekOutcome::Frame(frame)) => {
                                        clip.last_pts = frame.timestamp_secs;
                                        clip.last_emitted_pts = Some(frame.timestamp_secs);
                                        if playing_flag.load(Ordering::Acquire) {
                                            publish_frame(
                                                &latest_frame,
                                                &clip.path,
                                                frame,
                                                &repaint_cb,
                                            );
                                        }
                                    }
                                    Ok(SeekOutcome::Interrupted) => {
                                        if !playing_flag.load(Ordering::Acquire) {
                                            clip.playing = false;
                                        }
                                        while let Some(rem) = batch.pop_back() {
                                            pending.push_front(rem);
                                        }
                                        break;
                                    }
                                    Err(err) => {
                                        clip.playing = false;
                                        playing_flag.store(false, Ordering::Release);
                                        let _ = event_tx.send(PlayerEvent::Error {
                                            path: clip.path.clone(),
                                            message: err,
                                        });
                                        repaint_cb();
                                    }
                                }
                            }
                            clip.playback_origin_wall = Instant::now();
                            clip.playback_origin_pts = clip.last_pts;
                        }
                    }
                }
                PlayerCmd::UpdateLoopRange {
                    loop_start,
                    loop_end,
                } => {
                    if let Some(clip) = active.as_mut() {
                        clip.loop_start = loop_start.max(0.0);
                        clip.loop_end = loop_end.max(clip.loop_start + 0.1);
                    }
                }
            }
        }

        // If a command interrupted a seek or arrived during command handling, process it first.
        if !pending.is_empty() {
            continue;
        }

        // 3. If playing, decode and pace the next frame within [loop_start .. loop_end].
        if let Some(clip) = active.as_mut().filter(|c| c.playing) {
            if !playing_flag.load(Ordering::Acquire) {
                clip.playing = false;
                continue;
            }

            let next_sample = if let Some((sample, ts_secs)) = clip.pending_sample.take() {
                Ok(NextSample::Sample(sample, ts_secs))
            } else {
                read_next_sample(&clip.reader)
            };

            match next_sample {
                Ok(NextSample::Sample(sample, ts_secs))
                    if ts_secs <= clip.loop_end + 0.02 =>
                {
                    // Cap preview extraction/upload to ~30fps during continuous playback
                    // to cut CPU & memory bandwidth by >50% on 60fps clips.
                    if clip.last_emitted_pts.is_some_and(|last| {
                        ts_secs >= last && (ts_secs - last) < MIN_PREVIEW_FRAME_INTERVAL
                    }) {
                        clip.last_pts = ts_secs;
                        continue;
                    }

                    let target_elapsed = (ts_secs - clip.playback_origin_pts).max(0.0);
                    let now_elapsed = clip.playback_origin_wall.elapsed().as_secs_f64();
                    let delta = target_elapsed - now_elapsed;

                    let wait_secs = if delta < -PLAYBACK_STALL_REANCHOR_SECS {
                        // Fell behind (e.g. CPU stall): re-anchor so playback never sprints.
                        clip.playback_origin_wall = Instant::now();
                        clip.playback_origin_pts = ts_secs;
                        0.0
                    } else {
                        delta.clamp(0.0, MAX_FRAME_WAIT_SECS)
                    };

                    if wait_secs > 0.001 {
                        if !playing_flag.load(Ordering::Acquire) {
                            clip.pending_sample = Some((sample, ts_secs));
                            clip.playing = false;
                            continue;
                        }
                        match cmd_rx.recv_timeout(Duration::from_secs_f64(wait_secs)) {
                            Ok(cmd) => {
                                // Preserve the already-read sample so reader position & last_pts never desync.
                                clip.pending_sample = Some((sample, ts_secs));
                                pending.push_back(cmd);
                                continue;
                            }
                            Err(RecvTimeoutError::Disconnected) => return,
                            Err(RecvTimeoutError::Timeout) => {}
                        }
                    }

                    if !playing_flag.load(Ordering::Acquire) {
                        clip.pending_sample = Some((sample, ts_secs));
                        clip.playing = false;
                        continue;
                    }

                    match extract_rgb32_frame(&clip.reader, &sample, ts_secs, clip.max_w, clip.max_h)
                    {
                        Ok(frame) => {
                            clip.last_pts = frame.timestamp_secs;
                            clip.last_emitted_pts = Some(frame.timestamp_secs);
                            if playing_flag.load(Ordering::Acquire) {
                                publish_frame(&latest_frame, &clip.path, frame, &repaint_cb);
                            } else {
                                clip.playing = false;
                            }
                        }
                        Err(err) => {
                            clip.playing = false;
                            playing_flag.store(false, Ordering::Release);
                            let _ = event_tx.send(PlayerEvent::Error {
                                path: clip.path.clone(),
                                message: err,
                            });
                            repaint_cb();
                        }
                    }
                }
                Ok(_) => {
                    // Reached loop_end or EOF -> seamlessly loop back to loop_start.
                    clip.pending_sample = None;
                    match seek_and_decode(
                        &clip.reader,
                        clip.loop_start,
                        clip.max_w,
                        clip.max_h,
                        || {
                            if !playing_flag.load(Ordering::Acquire) {
                                return true;
                            }
                            if let Ok(next_cmd) = cmd_rx.try_recv() {
                                pending.push_back(next_cmd);
                                true
                            } else {
                                false
                            }
                        },
                    ) {
                        Ok(SeekOutcome::Frame(frame)) => {
                            clip.last_pts = frame.timestamp_secs;
                            clip.last_emitted_pts = Some(frame.timestamp_secs);
                            clip.playback_origin_wall = Instant::now();
                            clip.playback_origin_pts = frame.timestamp_secs;
                            if playing_flag.load(Ordering::Acquire) {
                                publish_frame(&latest_frame, &clip.path, frame, &repaint_cb);
                            } else {
                                clip.playing = false;
                            }
                        }
                        Ok(SeekOutcome::Interrupted) => {
                            if !playing_flag.load(Ordering::Acquire) {
                                clip.playing = false;
                            }
                        }
                        Err(err) => {
                            clip.playing = false;
                            playing_flag.store(false, Ordering::Release);
                            let _ = event_tx.send(PlayerEvent::Error {
                                path: clip.path.clone(),
                                message: err,
                            });
                            repaint_cb();
                        }
                    }
                }
                Err(err) => {
                    clip.playing = false;
                    playing_flag.store(false, Ordering::Release);
                    let _ = event_tx.send(PlayerEvent::Error {
                        path: clip.path.clone(),
                        message: err,
                    });
                    repaint_cb();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn coalesce_merges_rapid_seeks_set_playing_and_respects_open_close() {
        let mut q = VecDeque::new();
        q.push_back(PlayerCmd::Seek(1.0));
        q.push_back(PlayerCmd::Seek(2.5));
        q.push_back(PlayerCmd::Seek(4.0));
        let out = coalesce_commands(&mut q);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], PlayerCmd::Seek(t) if (t - 4.0).abs() < 1e-6));

        let mut q2 = VecDeque::new();
        q2.push_back(PlayerCmd::Seek(3.0));
        q2.push_back(PlayerCmd::Close);
        let out2 = coalesce_commands(&mut q2);
        assert_eq!(out2.len(), 1);
        assert!(matches!(out2[0], PlayerCmd::Close));

        // Consecutive & interleaved SetPlaying commands coalesce to the latest one.
        let mut q3 = VecDeque::new();
        q3.push_back(PlayerCmd::SetPlaying {
            playing: true,
            loop_start: 0.0,
            loop_end: 10.0,
        });
        q3.push_back(PlayerCmd::SetPlaying {
            playing: false,
            loop_start: 0.0,
            loop_end: 10.0,
        });
        q3.push_back(PlayerCmd::SetPlaying {
            playing: true,
            loop_start: 1.0,
            loop_end: 8.0,
        });
        let out3 = coalesce_commands(&mut q3);
        assert_eq!(out3.len(), 1);
        assert!(matches!(
            out3[0],
            PlayerCmd::SetPlaying {
                playing: true,
                loop_start,
                loop_end
            } if (loop_start - 1.0).abs() < 1e-6 && (loop_end - 8.0).abs() < 1e-6
        ));
    }

    #[test]
    fn live_player_decodes_non_black_frames_filmstrip_and_seeks() {
        let sample = Path::new(r"D:\Clips\kripp_20261210_013122.mp4");
        if !sample.exists() {
            return;
        }

        let repaints = Arc::new(AtomicUsize::new(0));
        let repaints_cb = repaints.clone();
        let player = ClipPlayer::spawn(Arc::new(move || {
            repaints_cb.fetch_add(1, Ordering::Relaxed);
        }));

        player.open(sample.to_path_buf(), PREVIEW_MAX_W, PREVIEW_MAX_H);

        // Wait for initial frame + 8 filmstrip thumbnails.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut initial_frame: Option<DecodedFrame> = None;
        let mut thumbs_seen = [false; FILMSTRIP_COUNT];

        while Instant::now() < deadline {
            if let Some((_, frame)) = player.take_latest_frame() {
                if initial_frame.is_none() {
                    initial_frame = Some(frame);
                }
            }
            while let Some(ev) = player.try_recv() {
                match ev {
                    PlayerEvent::FilmstripThumb { index, frame, .. } => {
                        assert!(index < FILMSTRIP_COUNT);
                        assert!(frame.width > 0 && frame.width <= FILMSTRIP_W as usize);
                        assert!(frame.height > 0 && frame.height <= FILMSTRIP_H as usize);
                        assert_eq!(frame.rgba.len(), frame.width * frame.height * 4);
                        thumbs_seen[index] = true;
                    }
                    PlayerEvent::Error { message, .. } => {
                        panic!("Unexpected player error: {message}");
                    }
                }
            }

            if initial_frame.is_some() && thumbs_seen.iter().all(|&b| b) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        let f0 = initial_frame.expect("should receive initial preview frame");
        assert!(f0.width > 0 && f0.width <= PREVIEW_MAX_W as usize);
        assert!(f0.height > 0 && f0.height <= PREVIEW_MAX_H as usize);
        assert_eq!(f0.rgba.len(), f0.width * f0.height * 4);
        // Verify alpha channel is 255 and image has real non-black RGB content.
        assert!(f0.rgba.chunks_exact(4).all(|px| px[3] == 255));
        let non_black = f0
            .rgba
            .chunks_exact(4)
            .any(|px| px[0] > 8 || px[1] > 8 || px[2] > 8);
        assert!(
            non_black,
            "decoded preview frame should contain non-black RGB pixels"
        );
        assert!(
            thumbs_seen.iter().all(|&b| b),
            "expected all {FILMSTRIP_COUNT} filmstrip thumbnails, got {thumbs_seen:?}"
        );
        assert!(repaints.load(Ordering::Relaxed) >= FILMSTRIP_COUNT + 1);

        // Verify seeking updates timestamp & produces a valid frame.
        player.seek(3.0);
        let seek_deadline = Instant::now() + Duration::from_secs(5);
        let mut seek_frame: Option<DecodedFrame> = None;
        while Instant::now() < seek_deadline {
            if let Some((_, frame)) = player.take_latest_frame() {
                if frame.timestamp_secs >= 2.5 {
                    seek_frame = Some(frame);
                    break;
                }
            }
            if let Some(PlayerEvent::Error { message, .. }) = player.try_recv() {
                panic!("Unexpected player error during seek: {message}");
            }
            thread::sleep(Duration::from_millis(10));
        }
        let fs = seek_frame.expect("seek(3.0) should produce a frame near 3.0s");
        assert!(
            (fs.timestamp_secs - 3.0).abs() < 1.0,
            "seeked frame ts={}s",
            fs.timestamp_secs
        );

        player.close();
    }

    #[test]
    fn rapid_play_pause_and_seek_stress_stays_responsive() {
        let sample = Path::new(r"D:\Clips\kripp_20261210_013122.mp4");
        if !sample.exists() {
            return;
        }

        let repaints = Arc::new(AtomicUsize::new(0));
        let repaints_cb = repaints.clone();
        let player = ClipPlayer::spawn(Arc::new(move || {
            repaints_cb.fetch_add(1, Ordering::Relaxed);
        }));

        player.open(sample.to_path_buf(), PREVIEW_MAX_W, PREVIEW_MAX_H);

        // Wait for initial frame so clip is open.
        let open_deadline = Instant::now() + Duration::from_secs(5);
        let mut got_initial = false;
        while Instant::now() < open_deadline {
            if player.take_latest_frame().is_some() {
                got_initial = true;
                break;
            }
            while let Some(ev) = player.try_recv() {
                if let PlayerEvent::Error { message, .. } = ev {
                    panic!("Unexpected player error on open: {message}");
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(got_initial, "expected initial frame before stress test");

        // Rapidly toggle play/pause and seek 24 times.
        let mut playing = false;
        for i in 0..24 {
            playing = !playing;
            player.set_playing(playing, 0.5, 8.0);
            if i % 3 == 0 {
                let target = 0.5 + ((i % 7) as f64) * 0.9;
                player.seek(target);
            }
            thread::sleep(Duration::from_millis(15));
            let _ = player.take_latest_frame();
            while let Some(ev) = player.try_recv() {
                if let PlayerEvent::Error { message, .. } = ev {
                    panic!("Unexpected player error during stress toggle #{i}: {message}");
                }
            }
        }

        // End in playing state and verify continuous playback advances cleanly.
        player.set_playing(true, 1.0, 8.0);
        let play_deadline = Instant::now() + Duration::from_secs(3);
        let mut play_frames = 0usize;
        let mut first_ts: Option<f64> = None;
        let mut last_ts: f64 = 0.0;
        while Instant::now() < play_deadline {
            if let Some((_, frame)) = player.take_latest_frame() {
                assert!(frame.width > 0 && frame.height > 0);
                assert_eq!(frame.rgba.len(), frame.width * frame.height * 4);
                if first_ts.is_none() {
                    first_ts = Some(frame.timestamp_secs);
                }
                last_ts = frame.timestamp_secs;
                play_frames += 1;
                if play_frames >= 5 {
                    break;
                }
            }
            while let Some(ev) = player.try_recv() {
                if let PlayerEvent::Error { message, .. } = ev {
                    panic!("Unexpected player error during post-stress playback: {message}");
                }
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            play_frames >= 3,
            "expected smooth post-stress playback frames, got {play_frames}"
        );
        assert!(
            last_ts >= first_ts.unwrap_or(0.0),
            "expected playback timestamps to advance: first={first_ts:?}, last={last_ts}"
        );

        // Pause and verify clean, responsive shutdown (<2s).
        player.set_playing(false, 1.0, 8.0);
        let shutdown_start = Instant::now();
        drop(player);
        assert!(
            shutdown_start.elapsed() < Duration::from_secs(2),
            "player shutdown took too long: {:?}",
            shutdown_start.elapsed()
        );
    }
}
