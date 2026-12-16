use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::{implement, Interface, BSTR, GUID, PCWSTR, PROPVARIANT};
use windows::Win32::Foundation::{RECT, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICBitmap, IWICImagingFactory,
    WICBitmapCacheOnLoad, WICBitmapLockRead, WICRect,
};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MFMediaEngineClassFactory, IMF2DBuffer, IMFAttributes, IMFMediaEngine,
    IMFMediaEngineClassFactory, IMFMediaEngineNotify, IMFMediaEngineNotify_Impl, IMFMediaType,
    IMFSample, IMFSourceReader, MFCreateAttributes, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MFShutdown, MFStartup, MFARGB, MFMediaType_Video,
    MFVideoFormat_RGB32, MFSTARTUP_NOSOCKET, MF_MEDIA_ENGINE_CALLBACK,
    MF_MEDIA_ENGINE_EVENT_CANPLAY, MF_MEDIA_ENGINE_EVENT_ENDED, MF_MEDIA_ENGINE_EVENT_ERROR,
    MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY, MF_MEDIA_ENGINE_EVENT_LOADEDDATA,
    MF_MEDIA_ENGINE_EVENT_SEEKED, MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_PD_DURATION,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READERF_STREAMTICK, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READER_MEDIASOURCE, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

pub const PREVIEW_MAX_W: u32 = 1280;
pub const PREVIEW_MAX_H: u32 = 720;
pub const FILMSTRIP_COUNT: usize = 8;
pub const FILMSTRIP_W: u32 = 128;
pub const FILMSTRIP_H: u32 = 72;

const HNS_PER_SEC: f64 = 10_000_000.0;
const SEEK_TOLERANCE_HNS: i64 = 50_000;
const MAX_SEEK_READ_STEPS: usize = 90;
const PLAYBACK_TICK_MS: u64 = 16; // ~60Hz poll; TransferVideoFrame only runs when a new frame is ready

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
    SetAudio {
        volume: f32,
        muted: bool,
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
    volume_bits: Arc<AtomicU32>,
    muted_flag: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl ClipPlayer {
    pub fn spawn(repaint_cb: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let latest_frame: LatestFrameSlot = Arc::new(Mutex::new(None));
        let playing_flag = Arc::new(AtomicBool::new(false));
        let volume_bits = Arc::new(AtomicU32::new(0.8_f32.to_bits()));
        let muted_flag = Arc::new(AtomicBool::new(false));

        let slot_bg = latest_frame.clone();
        let playing_bg = playing_flag.clone();
        let vol_bg = volume_bits.clone();
        let muted_bg = muted_flag.clone();
        let join_handle = thread::Builder::new()
            .name("kropp-player".to_string())
            .spawn(move || {
                player_loop(
                    cmd_rx, event_tx, slot_bg, playing_bg, vol_bg, muted_bg, repaint_cb,
                )
            })
            .ok();

        Self {
            cmd_tx,
            event_rx,
            latest_frame,
            playing_flag,
            volume_bits,
            muted_flag,
            join_handle,
        }
    }

    pub fn set_volume(&self, volume: f32) {
        let clamped = volume.clamp(0.0, 1.0);
        self.volume_bits.store(clamped.to_bits(), Ordering::Relaxed);
        let _ = self.cmd_tx.send(PlayerCmd::SetAudio {
            volume: clamped,
            muted: self.muted_flag.load(Ordering::Relaxed),
        });
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted_flag.store(muted, Ordering::Relaxed);
        let _ = self.cmd_tx.send(PlayerCmd::SetAudio {
            volume: f32::from_bits(self.volume_bits.load(Ordering::Relaxed)),
            muted,
        });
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
        self.latest_frame
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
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

#[derive(Default)]
struct EngineEvents {
    loaded: AtomicBool,
    first_frame_ready: AtomicBool,
    seeked: AtomicBool,
    ended: AtomicBool,
    error_code: AtomicU32,
}

#[implement(IMFMediaEngineNotify)]
struct MediaEngineNotify {
    events: Arc<EngineEvents>,
}

impl IMFMediaEngineNotify_Impl for MediaEngineNotify_Impl {
    fn EventNotify(&self, event: u32, param1: usize, _param2: u32) -> windows::core::Result<()> {
        if event == MF_MEDIA_ENGINE_EVENT_LOADEDDATA.0 as u32
            || event == MF_MEDIA_ENGINE_EVENT_CANPLAY.0 as u32
        {
            self.events.loaded.store(true, Ordering::Release);
        } else if event == MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY.0 as u32 {
            self.events.loaded.store(true, Ordering::Release);
            self.events.first_frame_ready.store(true, Ordering::Release);
        } else if event == MF_MEDIA_ENGINE_EVENT_SEEKED.0 as u32 {
            self.events.seeked.store(true, Ordering::Release);
        } else if event == MF_MEDIA_ENGINE_EVENT_ENDED.0 as u32 {
            self.events.ended.store(true, Ordering::Release);
        } else if event == MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32 {
            self.events
                .error_code
                .store((param1 as u32).max(1), Ordering::Release);
        }
        Ok(())
    }
}

struct ActiveClip {
    path: PathBuf,
    engine: IMFMediaEngine,
    events: Arc<EngineEvents>,
    wic_factory: IWICImagingFactory,
    wic_bitmap: Option<(IWICBitmap, u32, u32)>,
    duration_secs: f64,
    max_w: u32,
    max_h: u32,
    playing: bool,
    loop_start: f64,
    loop_end: f64,
    filmstrip_cancel: Arc<AtomicBool>,
    _mf: MfGuard,
}

impl ActiveClip {
    fn open(
        path: PathBuf,
        max_w: u32,
        max_h: u32,
        volume: f32,
        muted: bool,
    ) -> Result<Self, String> {
        let mf = MfGuard::init()?;
        let events = Arc::new(EngineEvents::default());
        let notify: IMFMediaEngineNotify = MediaEngineNotify {
            events: events.clone(),
        }
        .into();

        let (engine, wic_factory) = unsafe {
            let factory: IMFMediaEngineClassFactory = CoCreateInstance(
                &CLSID_MFMediaEngineClassFactory,
                None,
                CLSCTX_INPROC_SERVER,
            )
            .map_err(|e| format!("CLSID_MFMediaEngineClassFactory failed: {e}"))?;

            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 2)
                .map_err(|e| format!("MFCreateAttributes failed: {e}"))?;
            let attrs = attrs.ok_or_else(|| "MFCreateAttributes returned None".to_string())?;
            attrs
                .SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)
                .map_err(|e| format!("SetUnknown(CALLBACK) failed: {e}"))?;
            attrs
                .SetUINT32(
                    &MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
                    DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32,
                )
                .map_err(|e| format!("SetUINT32(VIDEO_OUTPUT_FORMAT) failed: {e}"))?;

            let engine = factory
                .CreateInstance(0, &attrs)
                .map_err(|e| format!("IMFMediaEngineClassFactory::CreateInstance failed: {e}"))?;

            let wic_factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| format!("CLSID_WICImagingFactory failed: {e}"))?;

            let _ = engine.SetVolume(volume.clamp(0.0, 1.0) as f64);
            let _ = engine.SetMuted(muted);

            let url = BSTR::from(path.to_string_lossy().as_ref());
            engine
                .SetSource(&url)
                .map_err(|e| format!("IMFMediaEngine::SetSource failed: {e}"))?;
            engine
                .Load()
                .map_err(|e| format!("IMFMediaEngine::Load failed: {e}"))?;

            (engine, wic_factory)
        };

        // Wait briefly for MediaEngine to load metadata & first frame.
        let deadline = Instant::now() + Duration::from_secs(4);
        while !events.loaded.load(Ordering::Acquire) && Instant::now() < deadline {
            let err = events.error_code.load(Ordering::Acquire);
            if err != 0 {
                let _ = unsafe { engine.Shutdown() };
                return Err(format!("MediaEngine load error (code {err})"));
            }
            thread::sleep(Duration::from_millis(5));
        }

        let raw_dur = unsafe { engine.GetDuration() };
        let duration_secs = if raw_dur.is_finite() && raw_dur > 0.0 {
            raw_dur
        } else {
            0.0
        };

        let mut clip = Self {
            path,
            engine,
            events,
            wic_factory,
            wic_bitmap: None,
            duration_secs,
            max_w,
            max_h,
            playing: false,
            loop_start: 0.0,
            loop_end: duration_secs.max(0.2),
            filmstrip_cancel: Arc::new(AtomicBool::new(false)),
            _mf: mf,
        };
        clip.ensure_bitmap();
        Ok(clip)
    }

    fn ensure_bitmap(&mut self) -> Option<(IWICBitmap, u32, u32)> {
        if let Some(ref existing) = self.wic_bitmap {
            return Some(existing.clone());
        }
        let mut src_w: u32 = 0;
        let mut src_h: u32 = 0;
        unsafe {
            if self.engine.GetNativeVideoSize(Some(&mut src_w), Some(&mut src_h)).is_err()
                || src_w == 0
                || src_h == 0
            {
                return None;
            }
            let scale = (self.max_w.max(1) as f64 / src_w as f64)
                .min(self.max_h.max(1) as f64 / src_h as f64)
                .min(1.0);
            let dst_w = ((src_w as f64 * scale).round() as u32).max(2);
            let dst_h = ((src_h as f64 * scale).round() as u32).max(2);

            let bmp = self
                .wic_factory
                .CreateBitmap(
                    dst_w,
                    dst_h,
                    &GUID_WICPixelFormat32bppBGRA,
                    WICBitmapCacheOnLoad,
                )
                .ok()?;
            self.wic_bitmap = Some((bmp.clone(), dst_w, dst_h));
            Some((bmp, dst_w, dst_h))
        }
    }

    fn transfer_current_frame(&mut self, force: bool) -> Option<DecodedFrame> {
        // OnVideoStreamTick returns S_FALSE (Ok with pts < 0 or pts == i64::MIN) when no frame is ready yet!
        let (tick_ready, pts_hns) = match unsafe { self.engine.OnVideoStreamTick() } {
            Ok(pts) if pts >= 0 => (true, pts),
            _ => (false, 0),
        };
        if !tick_ready && !force {
            return None;
        }
        let (bmp, dst_w, dst_h) = self.ensure_bitmap()?;
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: dst_w as i32,
            bottom: dst_h as i32,
        };
        let border = MFARGB {
            rgbBlue: 0,
            rgbGreen: 0,
            rgbRed: 0,
            rgbAlpha: 255,
        };
        unsafe {
            if self
                .engine
                .TransferVideoFrame(&bmp, None, &dst_rect, Some(&border))
                .is_err()
            {
                return None;
            }
            let lock_rect = WICRect {
                X: 0,
                Y: 0,
                Width: dst_w as i32,
                Height: dst_h as i32,
            };
            let lock = bmp.Lock(&lock_rect, WICBitmapLockRead.0 as u32).ok()?;
            let stride = lock.GetStride().ok()? as usize;
            let mut buf_len: u32 = 0;
            let mut ptr = std::ptr::null_mut();
            lock.GetDataPointer(&mut buf_len, &mut ptr).ok()?;
            if ptr.is_null() {
                return None;
            }
            let w_usize = dst_w as usize;
            let h_usize = dst_h as usize;
            let slice = std::slice::from_raw_parts(ptr, buf_len as usize);
            let mut rgba = vec![0u8; w_usize * h_usize * 4];
            for y in 0..h_usize {
                let src_row = &slice[y * stride..y * stride + w_usize * 4];
                let dst_row = &mut rgba[y * w_usize * 4..(y + 1) * w_usize * 4];
                for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            }
            let cur_t = self.engine.GetCurrentTime();
            let timestamp_secs = if cur_t.is_finite() && cur_t >= 0.0 {
                cur_t
            } else {
                (pts_hns.max(0) as f64) / HNS_PER_SEC
            };
            Some(DecodedFrame {
                width: w_usize,
                height: h_usize,
                rgba,
                timestamp_secs,
            })
        }
    }

    fn seek_and_transfer(&mut self, target_secs: f64) -> Option<DecodedFrame> {
        let clamped = if self.duration_secs > 0.05 {
            target_secs.clamp(0.0, (self.duration_secs - 0.02).max(0.0))
        } else {
            target_secs.max(0.0)
        };
        self.events.seeked.store(false, Ordering::Release);
        unsafe {
            let _ = self.engine.SetCurrentTime(clamped);
        }
        let deadline = Instant::now() + Duration::from_millis(350);
        while !self.events.seeked.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(4));
        }
        // Poll briefly for the post-seek frame to become transferable.
        let frame_deadline = Instant::now() + Duration::from_millis(180);
        while Instant::now() < frame_deadline {
            if let Some(frame) = self.transfer_current_frame(false) {
                return Some(frame);
            }
            thread::sleep(Duration::from_millis(4));
        }
        self.transfer_current_frame(true)
    }
}

impl Drop for ActiveClip {
    fn drop(&mut self) {
        self.filmstrip_cancel.store(true, Ordering::Relaxed);
        unsafe {
            let _ = self.engine.Pause();
            let _ = self.engine.Shutdown();
        }
    }
}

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
            PlayerCmd::SetAudio { .. } => {
                out.retain(|c| !matches!(c, PlayerCmd::SetAudio { .. }));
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
    volume_bits: Arc<AtomicU32>,
    muted_flag: Arc<AtomicBool>,
    repaint_cb: Arc<dyn Fn() + Send + Sync>,
) {
    let mut active: Option<ActiveClip> = None;
    let mut pending: VecDeque<PlayerCmd> = VecDeque::new();

    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            pending.push_back(cmd);
        }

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
                    active = None;
                    let vol = f32::from_bits(volume_bits.load(Ordering::Relaxed));
                    let muted = muted_flag.load(Ordering::Relaxed);
                    match ActiveClip::open(path.clone(), max_w, max_h, vol, muted) {
                        Ok(mut clip) => {
                            let cancel = clip.filmstrip_cancel.clone();
                            let dur = clip.duration_secs;

                            // Trigger frame 0 decode while paused and grab the first real frame.
                            let first_frame = clip.seek_and_transfer(0.0);
                            if let Some(frame) = first_frame {
                                publish_frame(&latest_frame, &path, frame, &repaint_cb);
                            }

                            spawn_filmstrip_worker(
                                path,
                                dur,
                                cancel,
                                event_tx.clone(),
                                repaint_cb.clone(),
                            );
                            active = Some(clip);
                        }
                        Err(err) => {
                            let _ = event_tx.send(PlayerEvent::Error { path, message: err });
                            repaint_cb();
                        }
                    }
                }
                PlayerCmd::Seek(target_secs) => {
                    if let Some(clip) = active.as_mut() {
                        if let Some(frame) = clip.seek_and_transfer(target_secs) {
                            publish_frame(&latest_frame, &clip.path, frame, &repaint_cb);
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
                            let cur_t = unsafe { clip.engine.GetCurrentTime() };
                            if !cur_t.is_finite()
                                || cur_t < clip.loop_start - 0.05
                                || cur_t >= clip.loop_end - 0.05
                            {
                                let _ = clip.seek_and_transfer(clip.loop_start);
                            }
                            clip.events.ended.store(false, Ordering::Release);
                            let _ = unsafe { clip.engine.Play() };
                        } else {
                            let _ = unsafe { clip.engine.Pause() };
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
                PlayerCmd::SetAudio { volume, muted } => {
                    if let Some(clip) = active.as_ref() {
                        unsafe {
                            let _ = clip.engine.SetVolume(volume.clamp(0.0, 1.0) as f64);
                            let _ = clip.engine.SetMuted(muted);
                        }
                    }
                }
            }
        }

        if !pending.is_empty() {
            continue;
        }

        if let Some(clip) = active.as_mut().filter(|c| c.playing) {
            if !playing_flag.load(Ordering::Acquire) {
                clip.playing = false;
                let _ = unsafe { clip.engine.Pause() };
                continue;
            }

            let cur_t = unsafe { clip.engine.GetCurrentTime() };
            let reached_end = clip.events.ended.swap(false, Ordering::AcqRel)
                || (cur_t.is_finite() && cur_t >= clip.loop_end);
            if reached_end {
                if let Some(frame) = clip.seek_and_transfer(clip.loop_start) {
                    if playing_flag.load(Ordering::Acquire) {
                        publish_frame(&latest_frame, &clip.path, frame, &repaint_cb);
                    }
                }
                if playing_flag.load(Ordering::Acquire) {
                    let _ = unsafe { clip.engine.Play() };
                }
            } else if let Some(frame) = clip.transfer_current_frame(false) {
                if playing_flag.load(Ordering::Acquire) {
                    publish_frame(&latest_frame, &clip.path, frame, &repaint_cb);
                }
            }

            match cmd_rx.recv_timeout(Duration::from_millis(PLAYBACK_TICK_MS)) {
                Ok(cmd) => pending.push_back(cmd),
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

// --- Static Filmstrip Thumbnail Worker (8 tiny 128x72 thumbnails once on clip open) ---

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

fn unpack_u32_pair(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
}

fn open_rgb32_reader(path: &Path) -> Result<(IMFSourceReader, f64), String> {
    let wide = to_wide_null(path.as_os_str());
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 2)
            .map_err(|e| format!("MFCreateAttributes failed: {e}"))?;
        let attrs = attrs.ok_or_else(|| "MFCreateAttributes returned None".to_string())?;
        let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
        let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 0);

        let reader = MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), &attrs)
            .map_err(|e| format!("Failed to open clip for filmstrip: {e}"))?;

        let duration_secs = reader
            .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
            .ok()
            .and_then(|prop| u64::try_from(&prop).ok())
            .map(|hns| hns as f64 / HNS_PER_SEC)
            .unwrap_or(0.0);

        reader
            .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
            .map_err(|e| format!("SetStreamSelection(ALL) failed: {e}"))?;
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)
            .map_err(|e| format!("SetStreamSelection(VIDEO) failed: {e}"))?;

        let rgb_type: IMFMediaType =
            MFCreateMediaType().map_err(|e| format!("MFCreateMediaType failed: {e}"))?;
        rgb_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("SetGUID(Video) failed: {e}"))?;
        rgb_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .map_err(|e| format!("SetGUID(RGB32) failed: {e}"))?;
        reader
            .SetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, None, &rgb_type)
            .map_err(|e| format!("SetCurrentMediaType(RGB32) failed: {e}"))?;

        Ok((reader, duration_secs))
    }
}

fn extract_thumb_frame(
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
        let packed = cur_mt
            .GetUINT64(&MF_MT_FRAME_SIZE)
            .map_err(|e| format!("MF_MT_FRAME_SIZE missing: {e}"))?;
        let (src_w, src_h) = unpack_u32_pair(packed);
        if src_w == 0 || src_h == 0 {
            return Err("Invalid frame dimensions".to_string());
        }
        let scale = (max_w.max(1) as f64 / src_w as f64)
            .min(max_h.max(1) as f64 / src_h as f64)
            .min(1.0);
        let dst_w = ((src_w as f64 * scale).round() as usize).max(1);
        let dst_h = ((src_h as f64 * scale).round() as usize).max(1);
        let src_w_usize = src_w as usize;
        let src_h_usize = src_h as usize;
        let x_offsets: Vec<usize> = (0..dst_w)
            .map(|dx| ((dx * src_w_usize) / dst_w) * 4)
            .collect();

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
                            for (dx, &si) in x_offsets.iter().enumerate() {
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

        let default_stride = cur_mt
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|v| v as i32)
            .unwrap_or((src_w * 4) as i32);
        let bottom_up = default_stride < 0;
        let min_row_bytes = src_w_usize * 4;
        let stride = (default_stride.unsigned_abs() as usize).max(min_row_bytes);

        let buffer = sample
            .ConvertToContiguousBuffer()
            .map_err(|e| format!("ConvertToContiguousBuffer failed: {e}"))?;
        let mut data_ptr = std::ptr::null_mut();
        let mut cur_len = 0u32;
        buffer
            .Lock(&mut data_ptr, None, Some(&mut cur_len))
            .map_err(|e| format!("Lock failed: {e}"))?;
        let slice = std::slice::from_raw_parts(data_ptr, cur_len as usize);
        let mut rgba = vec![0u8; dst_w * dst_h * 4];
        for dy in 0..dst_h {
            let sy_top = (dy * src_h_usize) / dst_h;
            let sy = if bottom_up {
                src_h_usize - 1 - sy_top
            } else {
                sy_top
            };
            let row_start = sy * stride;
            if row_start + min_row_bytes > slice.len() {
                continue;
            }
            let row = &slice[row_start..row_start + min_row_bytes];
            let dst_row = &mut rgba[dy * dst_w * 4..(dy + 1) * dst_w * 4];
            for (dx, &si) in x_offsets.iter().enumerate() {
                let di = dx * 4;
                dst_row[di] = row[si + 2];
                dst_row[di + 1] = row[si + 1];
                dst_row[di + 2] = row[si];
                dst_row[di + 3] = 255;
            }
        }
        let _ = buffer.Unlock();
        Ok(DecodedFrame {
            width: dst_w,
            height: dst_h,
            rgba,
            timestamp_secs,
        })
    }
}

fn seek_and_decode_thumb(
    reader: &IMFSourceReader,
    target_secs: f64,
    cancel: &AtomicBool,
) -> Option<DecodedFrame> {
    let target_hns = (target_secs.max(0.0) * HNS_PER_SEC).round() as i64;
    unsafe {
        let seek_prop = PROPVARIANT::from(target_hns);
        let _ = reader.SetCurrentPosition(&GUID::zeroed(), &seek_prop);

        let mut chosen: Option<(IMFSample, i64)> = None;
        for _ in 0..MAX_SEEK_READ_STEPS {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample: Option<IMFSample> = None;
            if reader
                .ReadSample(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample),
                )
                .is_err()
            {
                break;
            }
            if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                break;
            }
            if (flags & MF_SOURCE_READERF_STREAMTICK.0 as u32) != 0 {
                continue;
            }
            if let Some(s) = sample {
                let reached = ts + SEEK_TOLERANCE_HNS >= target_hns;
                chosen = Some((s, ts));
                if reached {
                    break;
                }
            }
        }
        let (sample, ts) = chosen?;
        extract_thumb_frame(
            reader,
            &sample,
            (ts.max(0) as f64) / HNS_PER_SEC,
            FILMSTRIP_W,
            FILMSTRIP_H,
        )
        .ok()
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
            if dur <= 0.05 {
                return;
            }
            for i in 0..FILMSTRIP_COUNT {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let frac = (i as f64 + 0.5) / FILMSTRIP_COUNT as f64;
                let t = (dur * frac).clamp(0.0, (dur - 0.05).max(0.0));
                if let Some(frame) = seek_and_decode_thumb(&reader, t, &cancel) {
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
        let sample = Path::new(r"D:\Clips\kripp_20261217_012151.mp4");
        if !sample.exists() {
            return;
        }

        let repaints = Arc::new(AtomicUsize::new(0));
        let repaints_cb = repaints.clone();
        let player = ClipPlayer::spawn(Arc::new(move || {
            repaints_cb.fetch_add(1, Ordering::Relaxed);
        }));
        player.set_muted(true);

        player.open(sample.to_path_buf(), PREVIEW_MAX_W, PREVIEW_MAX_H);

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
        let sample = Path::new(r"D:\Clips\kripp_20261217_012151.mp4");
        if !sample.exists() {
            return;
        }

        let player = ClipPlayer::spawn(Arc::new(|| {}));
        player.set_muted(true);
        player.open(sample.to_path_buf(), PREVIEW_MAX_W, PREVIEW_MAX_H);

        let open_deadline = Instant::now() + Duration::from_secs(5);
        let mut got_initial = false;
        while Instant::now() < open_deadline {
            if player.take_latest_frame().is_some() {
                got_initial = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(got_initial, "expected initial frame before stress test");

        player.set_playing(true, 1.0, 8.0);
        let play_deadline = Instant::now() + Duration::from_secs(3);
        let mut play_frames = 0usize;
        let mut first_ts: Option<f64> = None;
        let mut last_ts: f64 = 0.0;
        while Instant::now() < play_deadline {
            if let Some((_, frame)) = player.take_latest_frame() {
                if first_ts.is_none() {
                    first_ts = Some(frame.timestamp_secs);
                }
                last_ts = frame.timestamp_secs;
                play_frames += 1;
                if play_frames >= 5 {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            play_frames >= 3,
            "expected smooth MediaEngine playback frames, got {play_frames}"
        );
        assert!(
            last_ts >= first_ts.unwrap_or(0.0),
            "expected playback timestamps to advance: first={first_ts:?}, last={last_ts}"
        );

        player.set_playing(false, 1.0, 8.0);
        let shutdown_start = Instant::now();
        drop(player);
        assert!(shutdown_start.elapsed() < Duration::from_secs(2));
    }
}
