use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Foundation::{EventRegistrationToken, TimeSpan, TypedEventHandler};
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
    DXGI_ERROR_NOT_FOUND,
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
    /// (e.g. static desktop) to sustain constant 60fps CFR.
    pub is_new_frame: bool,
}

/// Extensible video capture source abstraction backed by zero-copy [`WgcMonitorCapture`].
pub trait VideoSource {
    fn width(&self) -> u32;
    fn height(&self) -> u32;
    fn device(&self) -> &ID3D11Device;
    fn context(&self) -> &ID3D11DeviceContext;
    fn backend_name(&self) -> &'static str;
    fn acquire_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>>;
}

/// Reusable GPU VRAM texture cache so we can immediately release WGC capture frames
/// and re-submit the last captured VRAM surface on static frames for steady 60fps CFR.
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

    fn snapshot(&self, is_new_frame: bool) -> Option<CapturedFrame> {
        self.texture.as_ref().map(|tex| CapturedFrame {
            texture: tex.clone(),
            width: self.width,
            height: self.height,
            format: self.format,
            is_new_frame,
        })
    }
}

/// Double-buffered GPU VRAM slot shared between the `CreateFreeThreaded` WGC `FrameArrived`
/// worker callback (producer) and the 60fps `kripp-video` encoder thread (consumer).
///
/// The producer always copies into `slots[1 - front_idx]` and publishes it, while the consumer
/// clones `slots[front_idx]` under a nanosecond lock — so `FrameArrived` immediately returns
/// WGC frames (`frame.Close()`) without ever waiting on NVENC or tearing in-flight reads.
struct SharedFrameState {
    slots: [CachedGpuFrame; 2],
    front_idx: usize,
    has_new_frame: bool,
    pool_size: SizeInt32,
    pending_resize: Option<SizeInt32>,
}

impl SharedFrameState {
    fn new(pool_size: SizeInt32) -> Self {
        Self {
            slots: [CachedGpuFrame::new(), CachedGpuFrame::new()],
            front_idx: 0,
            has_new_frame: false,
            pool_size,
            pending_resize: None,
        }
    }

    fn take_latest(&mut self) -> (Option<CapturedFrame>, Option<SizeInt32>) {
        let pending_resize = self.pending_resize.take();
        let is_new = std::mem::replace(&mut self.has_new_frame, false);
        let frame = self.slots[self.front_idx].snapshot(is_new);
        (frame, pending_resize)
    }

    fn has_any_frame(&self) -> bool {
        self.slots[self.front_idx].texture.is_some()
    }
}

/// Number of frame buffers in the WGC `Direct3D11CaptureFramePool`.
/// 3 buffers prevent DWM backpressure stalls when Chromium/Discord contend with DWM.
const WGC_FRAME_POOL_BUFFERS: i32 = 3;

/// Settle delay after closing an old WGC session/pool before recreating it,
/// giving DWM and the GPU driver time to complete asynchronous teardown.
const WGC_RECREATE_SETTLE_WAIT: Duration = Duration::from_millis(150);

/// Computes a `GraphicsCaptureSession::MinUpdateInterval` for `target_fps`.
///
/// Uses 85% of the target frame interval (e.g. ~14.16ms for 60fps) so DWM throttles
/// high-refresh monitors (e.g. 320Hz -> ~64Hz) without phase-beating drops against 60Hz VSync.
pub(crate) fn min_update_interval_for_fps(target_fps: u32) -> TimeSpan {
    let fps = target_fps.max(1) as i64;
    let duration_100ns = ((10_000_000i64 * 85) / (100 * fps)).max(1);
    TimeSpan {
        Duration: duration_100ns,
    }
}

/// Zero-copy Windows.Graphics.Capture (WGC) monitor capturer using
/// `IGraphicsCaptureItemInterop::CreateForMonitor` + `Direct3D11CaptureFramePool::CreateFreeThreaded`
/// + `IDirect3DDxgiInterfaceAccess`, sharing the exact same `ID3D11Device` as the GPU encoder.
///
/// Works seamlessly across desktop, borderless, and Exclusive Fullscreen (FSE) games on
/// Windows 11 with zero yellow capture border (`SetIsBorderRequired(false)`) and automatic
/// session recovery on OS `GraphicsCaptureItem::Closed` events (sleep/lock/mode-switch).
pub struct WgcMonitorCapture {
    monitor_index: u32,
    target_fps: u32,
    monitor_handle: HMONITOR,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    frame_arrived_token: EventRegistrationToken,
    session: GraphicsCaptureSession,
    session_alive: Arc<AtomicBool>,
    pool_size: SizeInt32,
    border_disabled: bool,
    min_update_interval_applied: bool,
    item_closed: Arc<AtomicBool>,
    last_recreate_attempt: Option<Instant>,
    shared_state: Arc<Mutex<SharedFrameState>>,
}

impl WgcMonitorCapture {
    /// Creates a WGC monitor capturer on `monitor_index` (`0` = primary),
    /// creating a multithread-protected D3D11 device on the monitor's GPU adapter.
    pub fn new(monitor_index: u32, target_fps: u32) -> Result<Self> {
        let target_fps = target_fps.max(1);
        let (adapter, output) = find_adapter_and_output(monitor_index)?;
        let (_w, _h, monitor_handle) = get_output_info(&output)?;
        let (device, context) = create_multithreaded_d3d11_device(&adapter)?;

        let dxgi_device: IDXGIDevice = device
            .cast()
            .context("failed to cast ID3D11Device -> IDXGIDevice for WGC")?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
            .context("CreateDirect3D11DeviceFromDXGIDevice failed")?;
        let winrt_device: IDirect3DDevice = inspectable
            .cast()
            .context("failed to cast WinRT Direct3D device to IDirect3DDevice")?;

        let shared_state = Arc::new(Mutex::new(SharedFrameState::new(SizeInt32 {
            Width: 0,
            Height: 0,
        })));

        let (
            item,
            frame_pool,
            frame_arrived_token,
            session,
            session_alive,
            size,
            border_disabled,
            min_update_interval_applied,
            item_closed,
        ) = Self::create_capture_session(
            &device,
            &context,
            &winrt_device,
            monitor_handle,
            target_fps,
            &shared_state,
        )?;

        log::info!(
            "Windows.Graphics.Capture (WGC) initialized on monitor {} ({}x{}, buffers={}, borderless={}, min_interval={}, callback=FrameArrived)",
            monitor_index,
            size.Width,
            size.Height,
            WGC_FRAME_POOL_BUFFERS,
            border_disabled,
            min_update_interval_applied
        );

        Ok(Self {
            monitor_index,
            target_fps,
            monitor_handle,
            device,
            context,
            winrt_device,
            _item: item,
            frame_pool,
            frame_arrived_token,
            session,
            session_alive,
            pool_size: size,
            border_disabled,
            min_update_interval_applied,
            item_closed,
            last_recreate_attempt: None,
            shared_state,
        })
    }

    fn create_capture_session(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        winrt_device: &IDirect3DDevice,
        monitor_handle: HMONITOR,
        target_fps: u32,
        shared_state: &Arc<Mutex<SharedFrameState>>,
    ) -> Result<(
        GraphicsCaptureItem,
        Direct3D11CaptureFramePool,
        EventRegistrationToken,
        GraphicsCaptureSession,
        Arc<AtomicBool>,
        SizeInt32,
        bool,
        bool,
        Arc<AtomicBool>,
    )> {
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

        shared_state.lock().pool_size = size;

        let item_closed = Arc::new(AtomicBool::new(false));
        let closed_flag = Arc::clone(&item_closed);
        let handler = TypedEventHandler::new(
            move |_sender: &Option<GraphicsCaptureItem>,
                  _args: &Option<windows::core::IInspectable>| {
                closed_flag.store(true, Ordering::Release);
                Ok(())
            },
        );
        let _ = item.Closed(&handler);

        // CreateFreeThreaded delivers frames on an internal DWM worker pool without needing
        // a WinRT DispatcherQueue on our capture thread.
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            WGC_FRAME_POOL_BUFFERS,
            size,
        )
        .context("Direct3D11CaptureFramePool::CreateFreeThreaded failed")?;

        // Register FrameArrived so every WGC frame is immediately VRAM-copied and returned
        // (`frame.Close()`) on arrival, keeping the DWM frame pool empty between 60fps ticks.
        let session_alive = Arc::new(AtomicBool::new(true));
        let cb_alive = Arc::clone(&session_alive);
        let cb_state = Arc::clone(shared_state);
        let cb_device = device.clone();
        let cb_context = context.clone();
        let frame_arrived_handler = TypedEventHandler::new(
            move |sender: &Option<Direct3D11CaptureFramePool>,
                  _args: &Option<windows::core::IInspectable>| {
                let Some(pool) = sender.as_ref() else {
                    return Ok(());
                };
                Self::on_frame_arrived(pool, &cb_alive, &cb_state, &cb_device, &cb_context);
                Ok(())
            },
        );
        let frame_arrived_token = frame_pool
            .FrameArrived(&frame_arrived_handler)
            .context("Direct3D11CaptureFramePool::FrameArrived registration failed")?;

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

        // Throttle DWM frame notifications on high-refresh monitors (Windows 11 24H2 / SDK 26100+).
        let interval = min_update_interval_for_fps(target_fps);
        let min_update_interval_applied = match session.SetMinUpdateInterval(interval) {
            Ok(()) => true,
            Err(e) => {
                log::debug!("WGC SetMinUpdateInterval not supported on this OS build: {e:?}");
                false
            }
        };

        session
            .StartCapture()
            .context("GraphicsCaptureSession::StartCapture failed")?;

        Ok((
            item,
            frame_pool,
            frame_arrived_token,
            session,
            session_alive,
            size,
            border_disabled,
            min_update_interval_applied,
            item_closed,
        ))
    }

    /// Free-threaded `FrameArrived` handler: drains queued frames, GPU-copies only the newest
    /// surface into the back VRAM slot, and immediately calls `frame.Close()` to release the
    /// buffer back to DWM.
    fn on_frame_arrived(
        pool: &Direct3D11CaptureFramePool,
        session_alive: &AtomicBool,
        shared_state: &Mutex<SharedFrameState>,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) {
        let mut latest: Option<Direct3D11CaptureFrame> = None;
        while let Ok(frame) = pool.TryGetNextFrame() {
            if let Some(prev) = latest.replace(frame) {
                let _ = prev.Close();
            }
        }

        let Some(frame) = latest else {
            return;
        };

        if !session_alive.load(Ordering::Acquire) {
            let _ = frame.Close();
            return;
        }

        let copy_res: Result<()> = (|| {
            let content_size = frame
                .ContentSize()
                .context("Direct3D11CaptureFrame::ContentSize failed")?;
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

            let mut state = shared_state.lock();
            if content_size.Width > 0
                && content_size.Height > 0
                && content_size != state.pool_size
            {
                state.pending_resize = Some(content_size);
            }
            let back_idx = 1 - state.front_idx;
            state.slots[back_idx].copy_from_gpu(
                device,
                context,
                &wgc_tex,
                copy_w,
                copy_h,
                &src_desc,
            )?;
            state.front_idx = back_idx;
            state.has_new_frame = true;
            Ok(())
        })();

        // Always release the WGC frame back to the pool immediately.
        let _ = frame.Close();

        if let Err(e) = copy_res {
            log::debug!("WGC FrameArrived copy skipped: {e:#}");
        }
    }

    /// Rebuilds the WGC capture session after `GraphicsCaptureItem::Closed` (e.g. monitor
    /// sleep/wake, lock screen, UAC, or display mode switch).
    ///
    /// Unregisters `FrameArrived`, closes the previous session/pool, and flushes D3D11 with a
    /// settle wait before creating the replacement session so DWM never sees overlapping sessions.
    fn try_recreate_session(&mut self) {
        let now = Instant::now();
        if let Some(prev) = self.last_recreate_attempt {
            if now.saturating_duration_since(prev) < Duration::from_millis(500) {
                return;
            }
        }
        self.last_recreate_attempt = Some(now);

        // Tear down old WGC resources first and wait for DWM/GPU driver to settle.
        self.session_alive.store(false, Ordering::Release);
        let _ = self.frame_pool.RemoveFrameArrived(self.frame_arrived_token);
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
        unsafe {
            self.context.Flush();
        }
        std::thread::sleep(WGC_RECREATE_SETTLE_WAIT);

        let hmon = find_adapter_and_output(self.monitor_index)
            .ok()
            .and_then(|(_, out)| get_output_info(&out).ok())
            .map(|(_, _, h)| h)
            .unwrap_or(self.monitor_handle);

        match Self::create_capture_session(
            &self.device,
            &self.context,
            &self.winrt_device,
            hmon,
            self.target_fps,
            &self.shared_state,
        ) {
            Ok((
                item,
                frame_pool,
                frame_arrived_token,
                session,
                session_alive,
                size,
                border_disabled,
                min_update_interval_applied,
                item_closed,
            )) => {
                self.monitor_handle = hmon;
                self._item = item;
                self.frame_pool = frame_pool;
                self.frame_arrived_token = frame_arrived_token;
                self.session = session;
                self.session_alive = session_alive;
                self.pool_size = size;
                self.border_disabled = border_disabled;
                self.min_update_interval_applied = min_update_interval_applied;
                self.item_closed = item_closed;
                log::info!(
                    "WGC session closed by OS (sleep/lock/mode-switch); recreated seamlessly ({}x{}, borderless={}, min_interval={})",
                    size.Width,
                    size.Height,
                    border_disabled,
                    min_update_interval_applied
                );
            }
            Err(e) => {
                log::debug!(
                    "WGC session recreate deferred (display may still be off/locked): {e:#}"
                );
            }
        }
    }

    /// True if `GraphicsCaptureSession::SetIsBorderRequired(false)` succeeded (no yellow border).
    pub fn is_border_disabled(&self) -> bool {
        self.border_disabled
    }

    /// True if `GraphicsCaptureSession::SetMinUpdateInterval` succeeded (Win11 24H2+).
    pub fn is_min_update_interval_applied(&self) -> bool {
        self.min_update_interval_applied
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
        if self.item_closed.load(Ordering::Acquire) {
            self.try_recreate_session();
        }

        // Only wait for a frame if FrameArrived hasn't delivered the initial frame yet (startup).
        if timeout_ms > 0 && !self.shared_state.lock().has_any_frame() {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
                if self.shared_state.lock().has_any_frame() {
                    break;
                }
            }
        }

        let (frame_opt, pending_resize) = self.shared_state.lock().take_latest();

        if let Some(new_size) = pending_resize {
            if new_size != self.pool_size {
                log::info!(
                    "WGC content size changed {}x{} -> {}x{}; recreating frame pool",
                    self.pool_size.Width,
                    self.pool_size.Height,
                    new_size.Width,
                    new_size.Height
                );
                unsafe {
                    self.context.Flush();
                }
                std::thread::sleep(Duration::from_millis(50));
                self.frame_pool
                    .Recreate(
                        &self.winrt_device,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        WGC_FRAME_POOL_BUFFERS,
                        new_size,
                    )
                    .context("Direct3D11CaptureFramePool::Recreate failed")?;
                self.pool_size = new_size;
                self.shared_state.lock().pool_size = new_size;
            }
        }

        Ok(frame_opt)
    }
}

impl Drop for WgcMonitorCapture {
    fn drop(&mut self) {
        self.session_alive.store(false, Ordering::Release);
        let _ = self.frame_pool.RemoveFrameArrived(self.frame_arrived_token);
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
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
