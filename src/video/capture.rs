use anyhow::{anyhow, Context, Result};
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_BIND_RENDER_TARGET, D3D11_BOX, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIOutput,
    IDXGIOutput1, IDXGIOutputDuplication, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

/// Number of DXGI `ACCESS_LOST` events within [`DXGI_FALLBACK_WINDOW`] that triggers
/// automatic seamless fallback to Windows.Graphics.Capture (WGC).
const DXGI_FALLBACK_THRESHOLD: usize = 3;
/// Sliding time window for counting repeated DXGI `ACCESS_LOST` storms (e.g. FSE games).
const DXGI_FALLBACK_WINDOW: Duration = Duration::from_secs(2);
/// Initial delay before retrying `DuplicateOutput` after `DXGI_ERROR_ACCESS_LOST`.
const DXGI_INITIAL_BACKOFF: Duration = Duration::from_millis(150);
/// Maximum exponential backoff delay for DXGI re-acquisition retries.
const DXGI_MAX_BACKOFF: Duration = Duration::from_millis(1500);
/// Minimum interval between DXGI `ACCESS_LOST` warning log lines (prevents 60Hz log spam).
const DXGI_LOG_MIN_INTERVAL: Duration = Duration::from_secs(5);

/// A GPU-resident video frame returned by a [`VideoSource`].
///
/// The underlying texture lives in VRAM (`D3D11_USAGE_DEFAULT`) and can be passed
/// directly to `ID3D11VideoProcessor` without any CPU pixel copy.
pub struct CapturedFrame {
    pub texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    pub format: DXGI_FORMAT,
    /// True if a new desktop image arrived; false if the previous GPU frame was reused
    /// (e.g. static desktop on timeout) to sustain constant 60fps CFR.
    pub is_new_frame: bool,
}

/// Extensible video capture source abstraction.
///
/// Supports both [`DxgiDesktopCapture`] (DXGI Desktop Duplication), [`WgcMonitorCapture`]
/// (Windows.Graphics.Capture zero-copy monitor capture), and [`AdaptiveMonitorCapture`]
/// (auto-switching DXGI -> WGC seamlessly on Exclusive Fullscreen `ACCESS_LOST` storms).
pub trait VideoSource {
    fn width(&self) -> u32;
    fn height(&self) -> u32;
    fn device(&self) -> &ID3D11Device;
    fn context(&self) -> &ID3D11DeviceContext;
    fn backend_name(&self) -> &'static str;
    fn acquire_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>>;
}

/// Reusable GPU VRAM texture cache so we can immediately release DXGI / WGC capture
/// frames and re-submit the last captured VRAM surface on static frames for 60fps CFR.
struct CachedGpuFrame {
    texture: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl CachedGpuFrame {
    fn new() -> Self {
        Self {
            texture: None,
            width: 0,
            height: 0,
            format: DXGI_FORMAT(0),
        }
    }

    fn ensure_allocated(
        &mut self,
        device: &ID3D11Device,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Result<&ID3D11Texture2D> {
        let needs_alloc = self.texture.is_none()
            || self.width != width
            || self.height != height
            || self.format != format;

        if needs_alloc {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                // D3D11_BIND_RENDER_TARGET is required for ID3D11VideoDevice::CreateVideoProcessorInputView.
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };

            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe {
                device
                    .CreateTexture2D(&desc, None, Some(&mut tex))
                    .context("failed to create cached GPU desktop texture")?;
            }
            self.texture = tex;
            self.width = width;
            self.height = height;
            self.format = format;
        }

        self.texture
            .as_ref()
            .ok_or_else(|| anyhow!("cached GPU texture missing after allocation"))
    }

    /// Copies a full or clipped GPU texture into the persistent VRAM cache.
    fn copy_from_gpu(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        copy_width: u32,
        copy_height: u32,
        src_desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<CapturedFrame> {
        let w = copy_width.min(src_desc.Width).max(1);
        let h = copy_height.min(src_desc.Height).max(1);

        self.ensure_allocated(device, w, h, src_desc.Format)?;
        let cached = self
            .texture
            .as_ref()
            .ok_or_else(|| anyhow!("cached GPU texture missing"))?;

        unsafe {
            if w == src_desc.Width && h == src_desc.Height {
                // Pure GPU VRAM->VRAM blit (~0.05ms, zero CPU overhead).
                context.CopyResource(cached, src);
            } else {
                let src_box = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: w,
                    bottom: h,
                    back: 1,
                };
                context.CopySubresourceRegion(cached, 0, 0, 0, 0, src, 0, Some(&src_box));
            }
        }

        Ok(CapturedFrame {
            texture: cached.clone(),
            width: self.width,
            height: self.height,
            format: self.format,
            is_new_frame: true,
        })
    }

    fn reuse_last(&self) -> Option<CapturedFrame> {
        self.texture.as_ref().map(|tex| CapturedFrame {
            texture: tex.clone(),
            width: self.width,
            height: self.height,
            format: self.format,
            is_new_frame: false,
        })
    }
}

/// Tracks DXGI `ACCESS_LOST` retry backoff, log rate-limiting, and sliding-window
/// storm detection (used to decide when to fall back to WGC).
#[derive(Debug)]
pub(crate) struct AccessLostTracker {
    window: Duration,
    threshold: usize,
    initial_backoff: Duration,
    max_backoff: Duration,
    log_min_interval: Duration,
    recent_events: VecDeque<Instant>,
    current_backoff: Duration,
    next_retry_at: Option<Instant>,
    last_log_at: Option<Instant>,
    suppressed_logs: u64,
}

impl AccessLostTracker {
    pub(crate) fn new() -> Self {
        Self::with_params(
            DXGI_FALLBACK_WINDOW,
            DXGI_FALLBACK_THRESHOLD,
            DXGI_INITIAL_BACKOFF,
            DXGI_MAX_BACKOFF,
            DXGI_LOG_MIN_INTERVAL,
        )
    }

    pub(crate) fn with_params(
        window: Duration,
        threshold: usize,
        initial_backoff: Duration,
        max_backoff: Duration,
        log_min_interval: Duration,
    ) -> Self {
        Self {
            window,
            threshold,
            initial_backoff,
            max_backoff,
            log_min_interval,
            recent_events: VecDeque::new(),
            current_backoff: initial_backoff,
            next_retry_at: None,
            last_log_at: None,
            suppressed_logs: 0,
        }
    }

    fn prune(&mut self, now: Instant) {
        while let Some(&front) = self.recent_events.front() {
            if now.saturating_duration_since(front) > self.window {
                self.recent_events.pop_front();
            } else {
                break;
            }
        }
    }

    /// Records a DXGI `ACCESS_LOST` event at `now`.
    /// Returns `(should_log, suppressed_count_since_last_log, should_fallback_to_wgc)`.
    pub(crate) fn record_access_lost(&mut self, now: Instant) -> (bool, u64, bool) {
        self.prune(now);
        self.recent_events.push_back(now);

        let backoff = self.current_backoff;
        self.next_retry_at = Some(now + backoff);
        self.current_backoff = (self.current_backoff.saturating_mul(2)).min(self.max_backoff);

        let should_log = match self.last_log_at {
            None => true,
            Some(prev) => now.saturating_duration_since(prev) >= self.log_min_interval,
        };
        let suppressed = if should_log {
            self.last_log_at = Some(now);
            std::mem::take(&mut self.suppressed_logs)
        } else {
            self.suppressed_logs = self.suppressed_logs.saturating_add(1);
            0
        };

        let should_fallback = self.recent_events.len() >= self.threshold;
        (should_log, suppressed, should_fallback)
    }

    /// True if backoff has elapsed and DXGI is allowed to retry `DuplicateOutput`.
    pub(crate) fn can_retry(&self, now: Instant) -> bool {
        match self.next_retry_at {
            None => true,
            Some(t) => now >= t,
        }
    }

    /// Resets exponential backoff after a real desktop frame is acquired cleanly.
    pub(crate) fn record_success(&mut self) {
        self.current_backoff = self.initial_backoff;
        self.next_retry_at = None;
    }

    /// Schedules a backoff retry after a failed `DuplicateOutput` attempt and counts it
    /// toward the sliding fallback window so persistent `DuplicateOutput` failures (e.g.
    /// exclusive fullscreen or UAC blocking DXGI) also trigger seamless WGC fallback.
    pub(crate) fn record_reacquire_failure(&mut self, now: Instant) {
        self.prune(now);
        self.recent_events.push_back(now);
        let backoff = self.current_backoff;
        self.next_retry_at = Some(now + backoff);
        self.current_backoff = (self.current_backoff.saturating_mul(2)).min(self.max_backoff);
    }

    pub(crate) fn recent_count(&mut self, now: Instant) -> usize {
        self.prune(now);
        self.recent_events.len()
    }
}

/// Zero-copy DXGI Desktop Duplication capturer backed by a dedicated D3D11 device.
///
/// Handles `DXGI_ERROR_WAIT_TIMEOUT` (reusing the last VRAM frame for steady 60fps CFR)
/// and `DXGI_ERROR_ACCESS_LOST` with exponential retry backoff and rate-limited logging.
pub struct DxgiDesktopCapture {
    monitor_index: u32,
    monitor_handle: HMONITOR,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: Option<IDXGIOutputDuplication>,
    cache: CachedGpuFrame,
    output_width: u32,
    output_height: u32,
    access_lost: AccessLostTracker,
}

impl DxgiDesktopCapture {
    /// Creates a new DXGI Desktop Duplication capturer on `monitor_index` (`0` = primary).
    pub fn new(monitor_index: u32) -> Result<Self> {
        let (adapter, output) = find_adapter_and_output(monitor_index)?;
        let (output_width, output_height, monitor_handle) = get_output_info(&output)?;
        let (device, context) = create_multithreaded_d3d11_device(&adapter)?;
        let duplication = create_duplication(&device, &output)?;

        log::info!(
            "DXGI Desktop Duplication initialized on monitor {} ({}x{})",
            monitor_index,
            output_width,
            output_height
        );

        Ok(Self {
            monitor_index,
            monitor_handle,
            device,
            context,
            duplication: Some(duplication),
            cache: CachedGpuFrame::new(),
            output_width,
            output_height,
            access_lost: AccessLostTracker::new(),
        })
    }

    fn new_on_device(
        monitor_index: u32,
        monitor_handle: HMONITOR,
        output: &IDXGIOutput,
        output_width: u32,
        output_height: u32,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
    ) -> Result<Self> {
        let duplication = create_duplication(&device, output)?;
        log::info!(
            "DXGI Desktop Duplication initialized on monitor {} ({}x{})",
            monitor_index,
            output_width,
            output_height
        );
        Ok(Self {
            monitor_index,
            monitor_handle,
            device,
            context,
            duplication: Some(duplication),
            cache: CachedGpuFrame::new(),
            output_width,
            output_height,
            access_lost: AccessLostTracker::new(),
        })
    }

    pub fn monitor_handle(&self) -> HMONITOR {
        self.monitor_handle
    }

    /// True when DXGI has encountered repeated `ACCESS_LOST` events inside the sliding
    /// window (characteristic of Exclusive Fullscreen games like Overwatch).
    pub fn should_fallback_to_wgc(&mut self) -> bool {
        self.access_lost.recent_count(Instant::now()) >= DXGI_FALLBACK_THRESHOLD
    }

    fn handle_access_lost(&mut self, reason: &str) {
        self.duplication = None;
        let now = Instant::now();
        let (should_log, suppressed, _should_fallback) = self.access_lost.record_access_lost(now);
        if should_log {
            if suppressed > 0 {
                log::warn!(
                    "DXGI_ERROR_ACCESS_LOST ({reason}; {suppressed} similar event(s) suppressed); retrying with backoff"
                );
            } else {
                log::warn!(
                    "DXGI_ERROR_ACCESS_LOST ({reason}); retrying with backoff"
                );
            }
        }
    }

    fn try_reacquire_duplication(&mut self) -> Result<()> {
        let now = Instant::now();
        if !self.access_lost.can_retry(now) {
            return Err(anyhow!("DXGI re-acquire backing off"));
        }

        self.duplication = None;
        match (|| -> Result<(IDXGIOutputDuplication, u32, u32, HMONITOR)> {
            let (_adapter, output) = find_adapter_and_output(self.monitor_index)?;
            let (w, h, hmon) = get_output_info(&output)?;
            let dup = create_duplication(&self.device, &output)?;
            Ok((dup, w, h, hmon))
        })() {
            Ok((dup, w, h, hmon)) => {
                self.output_width = w;
                self.output_height = h;
                self.monitor_handle = hmon;
                self.duplication = Some(dup);
                log::debug!(
                    "DXGI Desktop Duplication re-acquired on monitor {} ({}x{})",
                    self.monitor_index,
                    w,
                    h
                );
                Ok(())
            }
            Err(e) => {
                self.access_lost.record_reacquire_failure(now);
                Err(e)
            }
        }
    }
}

impl VideoSource for DxgiDesktopCapture {
    fn width(&self) -> u32 {
        self.output_width
    }

    fn height(&self) -> u32 {
        self.output_height
    }

    fn device(&self) -> &ID3D11Device {
        &self.device
    }

    fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    fn backend_name(&self) -> &'static str {
        "DXGI Desktop Duplication"
    }

    fn acquire_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        if self.duplication.is_none() {
            if let Err(e) = self.try_reacquire_duplication() {
                log::trace!("DXGI duplication unavailable: {e:#}");
                return Ok(self.cache.reuse_last());
            }
        }

        let dup = match self.duplication.as_ref() {
            Some(d) => d.clone(),
            None => return Ok(self.cache.reuse_last()),
        };

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut desktop_resource = None;

        let acquire_res =
            unsafe { dup.AcquireNextFrame(timeout_ms, &mut frame_info, &mut desktop_resource) };

        match acquire_res {
            Ok(()) => {
                let copy_res: Result<CapturedFrame> = (|| {
                    let res = desktop_resource
                        .ok_or_else(|| anyhow!("AcquireNextFrame succeeded without a resource"))?;
                    let desktop_tex: ID3D11Texture2D = res
                        .cast()
                        .context("failed to cast DXGI desktop resource to ID3D11Texture2D")?;

                    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe {
                        desktop_tex.GetDesc(&mut src_desc);
                    }

                    self.output_width = src_desc.Width;
                    self.output_height = src_desc.Height;
                    self.cache.copy_from_gpu(
                        &self.device,
                        &self.context,
                        &desktop_tex,
                        src_desc.Width,
                        src_desc.Height,
                        &src_desc,
                    )
                })();

                let release_res = unsafe { dup.ReleaseFrame() };
                if let Err(e) = release_res {
                    if e.code() == DXGI_ERROR_ACCESS_LOST {
                        self.handle_access_lost("ReleaseFrame");
                    } else {
                        log::debug!("DXGI ReleaseFrame error: {e:?}");
                    }
                }

                let frame = copy_res?;
                self.access_lost.record_success();
                Ok(Some(frame))
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                // Screen did not change during timeout_ms; re-submit the last captured
                // VRAM frame so we sustain steady constant-frame-rate (CFR) output.
                Ok(self.cache.reuse_last())
            }
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                self.handle_access_lost("mode switch / fullscreen / UAC");
                Ok(self.cache.reuse_last())
            }
            Err(e) => {
                self.handle_access_lost(&format!("AcquireNextFrame {:?}", e.code()));
                Ok(self.cache.reuse_last())
            }
        }
    }
}

/// Zero-copy Windows.Graphics.Capture (WGC) monitor capturer using
/// `IGraphicsCaptureItemInterop::CreateForMonitor` + `Direct3D11CaptureFramePool::CreateFreeThreaded`
/// + `IDirect3DDxgiInterfaceAccess`, sharing the exact same `ID3D11Device` as the GPU encoder.
///
/// Works seamlessly across desktop, borderless, and Exclusive Fullscreen (FSE) games on
/// Windows 11 with zero yellow capture border (`SetIsBorderRequired(false)`).
pub struct WgcMonitorCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    border_disabled: bool,
    cache: CachedGpuFrame,
}

impl WgcMonitorCapture {
    /// Creates a standalone WGC monitor capturer on `monitor_index` (`0` = primary),
    /// creating its own multithread-protected D3D11 device on the monitor's GPU adapter.
    pub fn new(monitor_index: u32) -> Result<Self> {
        let (adapter, output) = find_adapter_and_output(monitor_index)?;
        let (_w, _h, monitor_handle) = get_output_info(&output)?;
        let (device, context) = create_multithreaded_d3d11_device(&adapter)?;
        Self::new_on_device(monitor_handle, device, context)
    }

    /// Creates a WGC monitor capturer bound to an existing `ID3D11Device` so capture,
    /// `ID3D11VideoProcessor`, and `IMFDXGIDeviceManager` stay 100% zero-copy in VRAM.
    pub fn new_on_device(
        monitor_handle: HMONITOR,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
    ) -> Result<Self> {
        let dxgi_device: IDXGIDevice = device
            .cast()
            .context("failed to cast ID3D11Device -> IDXGIDevice for WGC")?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
            .context("CreateDirect3D11DeviceFromDXGIDevice failed")?;
        let winrt_device: IDirect3DDevice = inspectable
            .cast()
            .context("failed to cast WinRT Direct3D device to IDirect3DDevice")?;

        let interop: IGraphicsCaptureItemInterop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .context("failed to get IGraphicsCaptureItemInterop activation factory")?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(monitor_handle) }
            .context("IGraphicsCaptureItemInterop::CreateForMonitor failed")?;

        let size = item.Size().context("GraphicsCaptureItem::Size failed")?;
        if size.Width <= 0 || size.Height <= 0 {
            return Err(anyhow!(
                "WGC monitor GraphicsCaptureItem reported invalid size {}x{}",
                size.Width,
                size.Height
            ));
        }

        // CreateFreeThreaded delivers frames on an internal DWM worker pool without needing
        // a WinRT DispatcherQueue on our capture thread.
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .context("Direct3D11CaptureFramePool::CreateFreeThreaded failed")?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .context("Direct3D11CaptureFramePool::CreateCaptureSession failed")?;

        // Disable the yellow capture border on Windows 11 (21H2 / build 20348+).
        let border_disabled = match session.SetIsBorderRequired(false) {
            Ok(()) => true,
            Err(e) => {
                log::debug!("WGC SetIsBorderRequired(false) not supported: {e:?}");
                false
            }
        };
        let _ = session.SetIsCursorCaptureEnabled(true);

        session
            .StartCapture()
            .context("GraphicsCaptureSession::StartCapture failed")?;

        log::info!(
            "Windows.Graphics.Capture (WGC) initialized ({}x{}, borderless={})",
            size.Width,
            size.Height,
            border_disabled
        );

        Ok(Self {
            device,
            context,
            winrt_device,
            _item: item,
            frame_pool,
            session,
            pool_size: size,
            border_disabled,
            cache: CachedGpuFrame::new(),
        })
    }

    /// True if `GraphicsCaptureSession::SetIsBorderRequired(false)` succeeded (no yellow border).
    pub fn is_border_disabled(&self) -> bool {
        self.border_disabled
    }

    /// Drains all currently queued WGC frames and returns only the newest one, closing
    /// superseded frames immediately so high-refresh monitors (e.g. 320Hz) never stall the pool.
    fn drain_latest_frame(&self) -> Option<Direct3D11CaptureFrame> {
        let mut latest: Option<Direct3D11CaptureFrame> = None;
        while let Ok(frame) = self.frame_pool.TryGetNextFrame() {
            if let Some(prev) = latest.replace(frame) {
                let _ = prev.Close();
            }
        }
        latest
    }
}

impl VideoSource for WgcMonitorCapture {
    fn width(&self) -> u32 {
        self.pool_size.Width.max(1) as u32
    }

    fn height(&self) -> u32 {
        self.pool_size.Height.max(1) as u32
    }

    fn device(&self) -> &ID3D11Device {
        &self.device
    }

    fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    fn backend_name(&self) -> &'static str {
        "Windows.Graphics.Capture (WGC)"
    }

    fn acquire_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        let mut latest = self.drain_latest_frame();

        // Only wait for a frame if we haven't captured any frame yet (startup).
        if latest.is_none() && self.cache.texture.is_none() && timeout_ms > 0 {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
                latest = self.drain_latest_frame();
                if latest.is_some() {
                    break;
                }
            }
        }

        let Some(frame) = latest else {
            // Static desktop or no new frame since last tick -> reuse cached VRAM texture for 60fps CFR.
            return Ok(self.cache.reuse_last());
        };

        let copy_res: Result<CapturedFrame> = (|| {
            let content_size = frame
                .ContentSize()
                .context("Direct3D11CaptureFrame::ContentSize failed")?;

            // Recreate pool seamlessly if the monitor/game changed resolution.
            if content_size.Width > 0
                && content_size.Height > 0
                && content_size != self.pool_size
            {
                log::info!(
                    "WGC content size changed {}x{} -> {}x{}; recreating frame pool",
                    self.pool_size.Width,
                    self.pool_size.Height,
                    content_size.Width,
                    content_size.Height
                );
                self.frame_pool
                    .Recreate(
                        &self.winrt_device,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        2,
                        content_size,
                    )
                    .context("Direct3D11CaptureFramePool::Recreate failed")?;
                self.pool_size = content_size;
            }

            let surface = frame
                .Surface()
                .context("Direct3D11CaptureFrame::Surface failed")?;
            let access: IDirect3DDxgiInterfaceAccess = surface
                .cast()
                .context("failed to cast WGC surface to IDirect3DDxgiInterfaceAccess")?;
            let wgc_tex: ID3D11Texture2D = unsafe { access.GetInterface() }
                .context("IDirect3DDxgiInterfaceAccess::GetInterface(ID3D11Texture2D) failed")?;

            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe {
                wgc_tex.GetDesc(&mut src_desc);
            }

            let copy_w = if content_size.Width > 0 {
                content_size.Width as u32
            } else {
                src_desc.Width
            };
            let copy_h = if content_size.Height > 0 {
                content_size.Height as u32
            } else {
                src_desc.Height
            };

            self.cache.copy_from_gpu(
                &self.device,
                &self.context,
                &wgc_tex,
                copy_w,
                copy_h,
                &src_desc,
            )
        })();

        // Immediately release frame back to the WGC pool.
        let _ = frame.Close();

        Ok(Some(copy_res?))
    }
}

impl Drop for WgcMonitorCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

enum ActiveBackend {
    Dxgi(DxgiDesktopCapture),
    Wgc(WgcMonitorCapture),
}

/// Adaptive monitor capture that starts on DXGI Desktop Duplication and seamlessly
/// falls back to zero-copy Windows.Graphics.Capture (WGC) on the **same `ID3D11Device`**
/// if DXGI fails on startup (e.g. game already in Exclusive Fullscreen) or hits repeated
/// `DXGI_ERROR_ACCESS_LOST` storms (`>= 3` within 2s).
///
/// Because both backends share the exact same `ID3D11Device`, switching from DXGI to WGC
/// requires zero encoder restart and drops zero GOPs.
pub struct AdaptiveMonitorCapture {
    monitor_index: u32,
    monitor_handle: HMONITOR,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    backend: ActiveBackend,
    wgc_attempted_and_failed: bool,
}

impl AdaptiveMonitorCapture {
    /// Initializes monitor capture on `monitor_index` (`0` = primary), starting with
    /// DXGI Desktop Duplication and falling back immediately to WGC if DXGI cannot attach
    /// (for instance when a game is already running in Exclusive Fullscreen).
    pub fn new(monitor_index: u32) -> Result<Self> {
        let (adapter, output) = find_adapter_and_output(monitor_index)?;
        let (output_width, output_height, monitor_handle) = get_output_info(&output)?;
        let (device, context) = create_multithreaded_d3d11_device(&adapter)?;

        match DxgiDesktopCapture::new_on_device(
            monitor_index,
            monitor_handle,
            &output,
            output_width,
            output_height,
            device.clone(),
            context.clone(),
        ) {
            Ok(dxgi) => Ok(Self {
                monitor_index,
                monitor_handle,
                device,
                context,
                backend: ActiveBackend::Dxgi(dxgi),
                wgc_attempted_and_failed: false,
            }),
            Err(dxgi_err) => {
                log::warn!(
                    "DXGI Desktop Duplication unavailable at startup ({dxgi_err:#}); starting directly with Windows.Graphics.Capture (WGC)"
                );
                let wgc = WgcMonitorCapture::new_on_device(
                    monitor_handle,
                    device.clone(),
                    context.clone(),
                )
                .with_context(|| {
                    format!("both DXGI ({dxgi_err:#}) and WGC fallback failed on monitor {monitor_index}")
                })?;
                Ok(Self {
                    monitor_index,
                    monitor_handle,
                    device,
                    context,
                    backend: ActiveBackend::Wgc(wgc),
                    wgc_attempted_and_failed: false,
                })
            }
        }
    }

    /// Switches from DXGI Desktop Duplication to zero-copy WGC on the same D3D11 device,
    /// preserving the last cached GPU frame for uninterrupted 60fps CFR output.
    fn switch_to_wgc(&mut self) {
        if self.wgc_attempted_and_failed {
            return;
        }
        // Refresh HMONITOR in case display topology changed, falling back to stored handle.
        let hmon = find_adapter_and_output(self.monitor_index)
            .ok()
            .and_then(|(_, out)| get_output_info(&out).ok())
            .map(|(_, _, h)| h)
            .unwrap_or(self.monitor_handle);
        self.monitor_handle = hmon;

        // Preserve any last cached VRAM texture across the backend handoff so even the
        // very first tick after switching never drops a frame.
        let prev_cache = match &mut self.backend {
            ActiveBackend::Dxgi(dxgi) => CachedGpuFrame {
                texture: dxgi.cache.texture.clone(),
                width: dxgi.cache.width,
                height: dxgi.cache.height,
                format: dxgi.cache.format,
            },
            ActiveBackend::Wgc(_) => return,
        };

        match WgcMonitorCapture::new_on_device(
            self.monitor_handle,
            self.device.clone(),
            self.context.clone(),
        ) {
            Ok(mut wgc) => {
                wgc.cache = prev_cache;
                log::info!(
                    "Switched monitor {} capture seamlessly from DXGI Desktop Duplication to Windows.Graphics.Capture (WGC, borderless={})",
                    self.monitor_index,
                    wgc.is_border_disabled()
                );
                self.backend = ActiveBackend::Wgc(wgc);
            }
            Err(e) => {
                self.wgc_attempted_and_failed = true;
                log::warn!(
                    "WGC fallback failed to initialize ({e:#}); continuing on backed-off DXGI Desktop Duplication"
                );
            }
        }
    }
}

impl VideoSource for AdaptiveMonitorCapture {
    fn width(&self) -> u32 {
        match &self.backend {
            ActiveBackend::Dxgi(d) => d.width(),
            ActiveBackend::Wgc(w) => w.width(),
        }
    }

    fn height(&self) -> u32 {
        match &self.backend {
            ActiveBackend::Dxgi(d) => d.height(),
            ActiveBackend::Wgc(w) => w.height(),
        }
    }

    fn device(&self) -> &ID3D11Device {
        &self.device
    }

    fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    fn backend_name(&self) -> &'static str {
        match &self.backend {
            ActiveBackend::Dxgi(d) => d.backend_name(),
            ActiveBackend::Wgc(w) => w.backend_name(),
        }
    }

    fn acquire_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        match &mut self.backend {
            ActiveBackend::Dxgi(dxgi) => {
                let res = dxgi.acquire_frame(timeout_ms);
                if dxgi.should_fallback_to_wgc() {
                    self.switch_to_wgc();
                    if let ActiveBackend::Wgc(wgc) = &mut self.backend {
                        return wgc.acquire_frame(timeout_ms);
                    }
                }
                res
            }
            ActiveBackend::Wgc(wgc) => wgc.acquire_frame(timeout_ms),
        }
    }
}

fn find_adapter_and_output(monitor_index: u32) -> Result<(IDXGIAdapter1, IDXGIOutput)> {
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.context("CreateDXGIFactory1 failed")?;

    let mut current_monitor: u32 = 0;
    let mut adapter_idx: u32 = 0;

    loop {
        let adapter = match unsafe { factory.EnumAdapters1(adapter_idx) } {
            Ok(a) => a,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(e).context("IDXGIFactory1::EnumAdapters1 failed"),
        };

        let mut output_idx: u32 = 0;
        loop {
            match unsafe { adapter.EnumOutputs(output_idx) } {
                Ok(output) => {
                    if current_monitor == monitor_index {
                        return Ok((adapter, output));
                    }
                    current_monitor += 1;
                    output_idx += 1;
                }
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e).context("IDXGIAdapter1::EnumOutputs failed"),
            }
        }

        adapter_idx += 1;
    }

    Err(anyhow!(
        "monitor_index {} not found (only {} DXGI output(s) detected)",
        monitor_index,
        current_monitor
    ))
}

fn get_output_info(output: &IDXGIOutput) -> Result<(u32, u32, HMONITOR)> {
    let desc = unsafe { output.GetDesc() }.context("IDXGIOutput::GetDesc failed")?;
    let w = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left).max(1) as u32;
    let h = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top).max(1) as u32;
    Ok((w, h, desc.Monitor))
}

fn create_multithreaded_d3d11_device(
    adapter: &IDXGIAdapter1,
) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let adapter_base: IDXGIAdapter = adapter.cast().context("cast IDXGIAdapter1 -> IDXGIAdapter")?;
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;

    unsafe {
        D3D11CreateDevice(
            &adapter_base,
            D3D_DRIVER_TYPE_UNKNOWN,
            None,
            flags,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .context("D3D11CreateDevice failed")?;
    }

    let device = device.ok_or_else(|| anyhow!("D3D11CreateDevice returned null device"))?;
    let context = context.ok_or_else(|| anyhow!("D3D11CreateDevice returned null context"))?;

    // Enable D3D11 multithread protection (required when sharing the device with
    // Media Foundation via IMFDXGIDeviceManager and Windows.Graphics.Capture).
    unsafe {
        let mt: ID3D11Multithread = device
            .cast()
            .context("failed to query ID3D11Multithread on D3D11 device")?;
        let _ = mt.SetMultithreadProtected(true);
    }

    Ok((device, context))
}

fn create_duplication(device: &ID3D11Device, output: &IDXGIOutput) -> Result<IDXGIOutputDuplication> {
    let output1: IDXGIOutput1 = output
        .cast()
        .context("failed to cast IDXGIOutput -> IDXGIOutput1")?;
    unsafe { output1.DuplicateOutput(device) }.context("IDXGIOutput1::DuplicateOutput failed")
}

/// High-resolution frame pacer using a Win32 high-resolution waitable timer
/// (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`) with automatic fallback to `timeBeginPeriod(1)`.
///
/// Keeps steady constant-frame-rate (CFR) timing (e.g. 60fps = 16.667ms) while keeping
/// CPU usage near 0% (no spin-wait loops).
pub struct FramePacer {
    fps: u64,
    origin: Instant,
    frame_index: u64,
    timer_handle: Option<HANDLE>,
    used_time_period: bool,
}

impl FramePacer {
    pub fn new(fps: u32) -> Self {
        let fps = fps.max(1) as u64;
        let timer_handle = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .ok()
        };

        let used_time_period = if timer_handle.is_none() {
            unsafe {
                timeBeginPeriod(1);
            }
            true
        } else {
            false
        };

        Self {
            fps,
            origin: Instant::now(),
            frame_index: 0,
            timer_handle,
            used_time_period,
        }
    }

    /// Returns the remaining time until the next scheduled frame tick.
    pub fn time_until_next_frame(&self) -> Duration {
        let target_ns = self.frame_index.saturating_mul(1_000_000_000) / self.fps;
        let target = self.origin + Duration::from_nanos(target_ns);
        target.saturating_duration_since(Instant::now())
    }

    /// Sleeps until the current scheduled frame tick, then advances `frame_index`.
    ///
    /// If we fell behind by more than 2 frame periods (e.g. after alt-tab/re-acquire),
    /// resynchronizes the pacing clock so we never burst-encode stale catch-up frames.
    pub fn wait_for_next_frame(&mut self) {
        let target_ns = self.frame_index.saturating_mul(1_000_000_000) / self.fps;
        let target = self.origin + Duration::from_nanos(target_ns);
        let now = Instant::now();

        if target > now {
            let remaining = target - now;
            self.sleep_precise(remaining);
        } else {
            let behind = now - target;
            let max_lag = Duration::from_nanos((2_000_000_000u64) / self.fps);
            if behind > max_lag {
                // Re-anchor origin to avoid catch-up burst.
                self.origin = now;
                self.frame_index = 0;
            }
        }

        self.frame_index = self.frame_index.saturating_add(1);
    }

    fn sleep_precise(&self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        if let Some(handle) = self.timer_handle {
            // Negative relative time in 100ns units for SetWaitableTimer.
            let ticks_100ns = (duration.as_nanos() / 100).max(1) as i64;
            let due_time: i64 = -ticks_100ns;
            let ok = unsafe { SetWaitableTimer(handle, &due_time, 0, None, None, false) };
            if ok.is_ok() {
                let wait_ms = (duration.as_millis() as u32).saturating_add(50);
                let res = unsafe { WaitForSingleObject(handle, wait_ms) };
                if res == WAIT_OBJECT_0 {
                    return;
                }
            }
        }
        std::thread::sleep(duration);
    }
}

impl Drop for FramePacer {
    fn drop(&mut self) {
        if let Some(handle) = self.timer_handle.take() {
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
        if self.used_time_period {
            unsafe {
                timeEndPeriod(1);
            }
        }
    }
}
