pub mod capture;
pub mod encoder;

use crate::config::VideoConfig;
use crate::types::{MediaClock, PacketSink};
use anyhow::{anyhow, Context, Result};
use capture::{AdaptiveMonitorCapture, FramePacer, VideoSource};
use encoder::{GpuBgraToNv12Converter, MfH264Encoder};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

/// Metadata returned once the video capture + hardware encoder pipeline has initialized.
struct VideoInitInfo {
    encoder_name: String,
    capture_backend: String,
    is_hardware: bool,
    uses_zero_copy_d3d11: bool,
}

/// Handle to a running video capture + H.264 encoding worker thread.
pub struct VideoPipelineHandle {
    encoder_name: String,
    capture_backend: String,
    is_hardware: bool,
    uses_zero_copy_d3d11: bool,
    join_handle: Option<JoinHandle<Result<()>>>,
}

impl VideoPipelineHandle {
    /// Human-readable friendly name of the active Media Foundation H.264 encoder
    /// (e.g. `"NVIDIA H.264 Encoder MFT"`).
    pub fn encoder_name(&self) -> &str {
        &self.encoder_name
    }

    /// Initial capture backend selected at startup (`"DXGI Desktop Duplication"` or
    /// `"Windows.Graphics.Capture (WGC)"`). Note: the pipeline may automatically
    /// switch from DXGI to WGC at runtime if an Exclusive Fullscreen game causes
    /// repeated `DXGI_ERROR_ACCESS_LOST` events.
    pub fn capture_backend(&self) -> &str {
        &self.capture_backend
    }

    /// True if a hardware MFT (such as NVENC) is active rather than the CPU software fallback.
    pub fn is_hardware(&self) -> bool {
        self.is_hardware
    }

    /// True if NV12 GPU textures are fed directly into the encoder via `IMFDXGIDeviceManager`
    /// with zero CPU pixel readback.
    pub fn uses_zero_copy_d3d11(&self) -> bool {
        self.uses_zero_copy_d3d11
    }

    /// Waits for the video pipeline thread to exit cleanly (after `running` is set to `false`).
    pub fn join(mut self) -> Result<()> {
        if let Some(handle) = self.join_handle.take() {
            match handle.join() {
                Ok(res) => res,
                Err(_) => Err(anyhow!("video pipeline thread panicked")),
            }
        } else {
            Ok(())
        }
    }
}

/// RAII guard for WinRT + COM multithreaded apartment initialization on the video thread.
struct WinRtComGuard {
    should_uninit: bool,
}

impl WinRtComGuard {
    fn init_mta() -> Result<Self> {
        match unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
            Ok(()) => Ok(Self {
                should_uninit: true,
            }),
            Err(e) if e.code() == RPC_E_CHANGED_MODE => {
                // Thread already initialized COM/WinRT in another apartment; don't uninit on drop.
                Ok(Self {
                    should_uninit: false,
                })
            }
            Err(e) => Err(e).context("RoInitialize(RO_INIT_MULTITHREADED) failed"),
        }
    }
}

impl Drop for WinRtComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                RoUninitialize();
            }
        }
    }
}

/// Spawns the dedicated zero-copy monitor capture (DXGI Desktop Duplication with automatic
/// seamless Windows.Graphics.Capture fallback for Exclusive Fullscreen games) -> GPU
/// BGRA-to-NV12 -> HW H.264 encoder pipeline.
///
/// Blocks briefly until D3D11, capture, and the Media Foundation H.264 encoder finish
/// initializing so startup errors fail fast and [`VideoPipelineHandle::encoder_name`]
/// is immediately available.
pub fn spawn_video_pipeline(
    config: VideoConfig,
    sink: Arc<dyn PacketSink>,
    clock: MediaClock,
    running: Arc<AtomicBool>,
) -> Result<VideoPipelineHandle> {
    let monitor_index = config.monitor_index;
    spawn_video_pipeline_with_factory(
        config,
        sink,
        clock,
        running,
        move || AdaptiveMonitorCapture::new(monitor_index),
    )
}

fn spawn_video_pipeline_with_factory<S, F>(
    config: VideoConfig,
    sink: Arc<dyn PacketSink>,
    clock: MediaClock,
    running: Arc<AtomicBool>,
    make_source: F,
) -> Result<VideoPipelineHandle>
where
    S: VideoSource + 'static,
    F: FnOnce() -> Result<S> + Send + 'static,
{
    let (init_tx, init_rx) = crossbeam_channel::bounded::<Result<VideoInitInfo>>(1);

    let join_handle = thread::Builder::new()
        .name("kripp-video".to_string())
        .spawn(move || run_video_thread(config, sink, clock, running, make_source, init_tx))
        .context("failed to spawn kripp-video thread")?;

    let init_info = init_rx
        .recv()
        .context("video pipeline thread exited unexpectedly during initialization")??;

    Ok(VideoPipelineHandle {
        encoder_name: init_info.encoder_name,
        capture_backend: init_info.capture_backend,
        is_hardware: init_info.is_hardware,
        uses_zero_copy_d3d11: init_info.uses_zero_copy_d3d11,
        join_handle: Some(join_handle),
    })
}

fn run_video_thread<S, F>(
    config: VideoConfig,
    sink: Arc<dyn PacketSink>,
    clock: MediaClock,
    running: Arc<AtomicBool>,
    make_source: F,
    init_tx: crossbeam_channel::Sender<Result<VideoInitInfo>>,
) -> Result<()>
where
    S: VideoSource,
    F: FnOnce() -> Result<S>,
{
    let _com = match WinRtComGuard::init_mta() {
        Ok(g) => g,
        Err(e) => {
            let _ = init_tx.send(Err(anyhow!("{e:#}")));
            return Err(e);
        }
    };

    let init_result = (|| -> Result<(S, GpuBgraToNv12Converter, MfH264Encoder)> {
        let capture = make_source().context("failed to initialize monitor capture")?;
        let converter = GpuBgraToNv12Converter::new(
            capture.device(),
            capture.context(),
            capture.width(),
            capture.height(),
            config.width,
            config.height,
            config.fps,
        )
        .context("failed to initialize GPU BGRA->NV12 VideoProcessor")?;
        let encoder = MfH264Encoder::new(config.clone(), capture.device(), capture.context())
            .context("failed to initialize Media Foundation H.264 encoder")?;
        Ok((capture, converter, encoder))
    })();

    let (mut capture, mut converter, mut encoder) = match init_result {
        Ok(parts) => parts,
        Err(e) => {
            let _ = init_tx.send(Err(anyhow!("{e:#}")));
            return Err(e);
        }
    };

    if let Some(cfg) = encoder.codec_config() {
        sink.set_video_config(cfg);
    }

    let init_info = VideoInitInfo {
        encoder_name: encoder.encoder_name().to_string(),
        capture_backend: capture.backend_name().to_string(),
        is_hardware: encoder.is_hardware(),
        uses_zero_copy_d3d11: encoder.uses_zero_copy_d3d11(),
    };
    let _ = init_tx.send(Ok(init_info));

    let mut pacer = FramePacer::new(config.fps);
    let mut has_first_frame = false;
    let mut consecutive_errors: u32 = 0;

    while running.load(Ordering::Relaxed) {
        pacer.wait_for_next_frame();
        if !running.load(Ordering::Relaxed) {
            break;
        }

        // Before the very first frame arrives, wait briefly (50ms) so we get an initial
        // desktop surface immediately; afterwards use 0ms non-blocking acquire so static
        // desktops instantly reuse the cached VRAM texture at rock-steady 60fps CFR.
        let timeout_ms = if has_first_frame { 0 } else { 50 };

        let frame_opt = match capture.acquire_frame(timeout_ms) {
            Ok(f) => f,
            Err(e) => {
                consecutive_errors += 1;
                if consecutive_errors == 1 || consecutive_errors % 60 == 0 {
                    log::warn!("Video capture acquire error (#{consecutive_errors}): {e:#}");
                }
                continue;
            }
        };

        let Some(frame) = frame_opt else {
            continue;
        };
        has_first_frame = true;

        let pts_100ns = clock.now_100ns();

        let nv12_tex = match converter.convert(&frame.texture, frame.width, frame.height) {
            Ok(tex) => tex,
            Err(e) => {
                consecutive_errors += 1;
                if consecutive_errors == 1 || consecutive_errors % 60 == 0 {
                    log::warn!("GPU BGRA->NV12 convert error (#{consecutive_errors}): {e:#}");
                }
                continue;
            }
        };

        match encoder.encode_nv12(&nv12_tex, pts_100ns) {
            Ok(out) => {
                consecutive_errors = 0;
                if let Some(cfg) = out.codec_config {
                    sink.set_video_config(cfg);
                }
                for pkt in out.packets {
                    sink.push_video(pkt);
                }
            }
            Err(e) => {
                consecutive_errors += 1;
                if consecutive_errors == 1 || consecutive_errors % 60 == 0 {
                    log::warn!("Video encode error (#{consecutive_errors}): {e:#}");
                }
            }
        }
    }

    // Drain any buffered frames in the hardware encoder before exiting.
    if let Ok(out) = encoder.drain() {
        if let Some(cfg) = out.codec_config {
            sink.set_video_config(cfg);
        }
        for pkt in out.packets {
            sink.push_video(pkt);
        }
    }

    log::info!("Video pipeline stopped cleanly");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AudioCodecConfig, EncodedAudioPacket, EncodedVideoPacket, VideoCodecConfig};
    use capture::{AccessLostTracker, WgcMonitorCapture};
    use encoder::{analyze_h264_access_unit, parse_annex_b_nalus};
    use parking_lot::Mutex;
    use std::time::{Duration, Instant};

    #[test]
    fn annex_b_parser_handles_3_and_4_byte_start_codes() {
        // [4-byte SC][SPS][3-byte SC][PPS][4-byte SC][IDR]
        let stream: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x2A, // SPS (type 7)
            0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C, 0x80, // PPS (type 8)
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x00, 0xFF, // IDR (type 5)
        ];

        let nalus = parse_annex_b_nalus(&stream);
        assert_eq!(nalus.len(), 3);
        assert_eq!(nalus[0], &[0x67, 0x64, 0x00, 0x2A]);
        assert_eq!(nalus[1], &[0x68, 0xEE, 0x3C, 0x80]);
        assert_eq!(nalus[2], &[0x65, 0x88, 0x84, 0x00, 0xFF]);

        let info = analyze_h264_access_unit(&stream);
        assert_eq!(info.sps.as_deref(), Some(&[0x67, 0x64, 0x00, 0x2A][..]));
        assert_eq!(info.pps.as_deref(), Some(&[0x68, 0xEE, 0x3C, 0x80][..]));
        assert!(info.is_keyframe);
        assert!(info.has_vcl_slice);
    }

    #[test]
    fn annex_b_analyzer_distinguishes_p_frame_and_param_only() {
        // Non-IDR P-slice (type 1)
        let p_frame = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x01, 0x02];
        let p_info = analyze_h264_access_unit(&p_frame);
        assert!(!p_info.is_keyframe);
        assert!(p_info.has_vcl_slice);
        assert!(p_info.sps.is_none());
        assert!(p_info.pps.is_none());

        // Parameter-sets-only packet (SPS + PPS, no VCL slice)
        let params_only = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1E,
            0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x38, 0x80,
        ];
        let param_info = analyze_h264_access_unit(&params_only);
        assert!(!param_info.is_keyframe);
        assert!(!param_info.has_vcl_slice);
        assert_eq!(param_info.sps.as_deref(), Some(&[0x67, 0x42, 0x00, 0x1E][..]));
        assert_eq!(param_info.pps.as_deref(), Some(&[0x68, 0xCE, 0x38, 0x80][..]));
    }

    #[test]
    fn annex_b_parser_handles_empty_and_garbage() {
        assert!(parse_annex_b_nalus(&[]).is_empty());
        assert!(parse_annex_b_nalus(&[0x01, 0x02, 0x03]).is_empty());
        assert!(parse_annex_b_nalus(&[0x00, 0x00, 0x01]).is_empty());
    }

    #[test]
    fn access_lost_tracker_backoff_rate_limit_and_wgc_fallback() {
        let mut tracker = AccessLostTracker::with_params(
            Duration::from_secs(2),
            3,
            Duration::from_millis(150),
            Duration::from_millis(1500),
            Duration::from_secs(5),
        );
        let t0 = Instant::now();

        // Event #1: logs immediately, backs off 150ms, not yet at fallback threshold.
        let (log1, sup1, fb1) = tracker.record_access_lost(t0);
        assert!(log1);
        assert_eq!(sup1, 0);
        assert!(!fb1);
        assert!(!tracker.can_retry(t0 + Duration::from_millis(100)));
        assert!(tracker.can_retry(t0 + Duration::from_millis(150)));

        // Event #2 at +200ms: log suppressed (within 5s), backoff doubles to 300ms.
        let t1 = t0 + Duration::from_millis(200);
        let (log2, sup2, fb2) = tracker.record_access_lost(t1);
        assert!(!log2);
        assert_eq!(sup2, 0);
        assert!(!fb2);
        assert!(!tracker.can_retry(t1 + Duration::from_millis(250)));
        assert!(tracker.can_retry(t1 + Duration::from_millis(300)));

        // Event #3 at +550ms: log still suppressed, triggers WGC fallback (>= 3 in 2s).
        let t2 = t0 + Duration::from_millis(550);
        let (log3, _sup3, fb3) = tracker.record_access_lost(t2);
        assert!(!log3);
        assert!(fb3);
        assert_eq!(tracker.recent_count(t2), 3);

        // After window expires (+3s), old events prune cleanly; after 5s log interval,
        // next log reports the 2 suppressed events.
        let t3 = t0 + Duration::from_secs(6);
        assert_eq!(tracker.recent_count(t3), 0);
        let (log4, sup4, fb4) = tracker.record_access_lost(t3);
        assert!(log4);
        assert_eq!(sup4, 2);
        assert!(!fb4);

        // Success resets backoff.
        tracker.record_success();
        assert!(tracker.can_retry(t3));
    }

    #[derive(Default)]
    struct TestSink {
        video_config: Mutex<Option<VideoCodecConfig>>,
        video_packets: Mutex<Vec<EncodedVideoPacket>>,
    }

    impl PacketSink for TestSink {
        fn set_video_config(&self, config: VideoCodecConfig) {
            *self.video_config.lock() = Some(config);
        }

        fn push_video(&self, packet: EncodedVideoPacket) {
            self.video_packets.lock().push(packet);
        }

        fn set_audio_config(&self, _config: AudioCodecConfig) {}
        fn push_audio(&self, _packet: EncodedAudioPacket) {}
    }

    fn verify_captured_stream(label: &str, sink: &TestSink, vcfg: &VideoCodecConfig) {
        assert_eq!(vcfg.width, 1920);
        assert_eq!(vcfg.height, 1080);
        assert_eq!(vcfg.fps, 60);
        assert!(!vcfg.sps.is_empty(), "SPS must not be empty");
        assert!(!vcfg.pps.is_empty(), "PPS must not be empty");
        assert_eq!(vcfg.sps[0] & 0x1F, 7, "SPS must be raw NALU type 7 without start code");
        assert_eq!(vcfg.pps[0] & 0x1F, 8, "PPS must be raw NALU type 8 without start code");

        let packets = sink.video_packets.lock();
        let keyframe_indices: Vec<usize> = packets
            .iter()
            .enumerate()
            .filter_map(|(i, p)| p.is_keyframe.then_some(i))
            .collect();
        let total_bytes: usize = packets.iter().map(|p| p.data.len()).sum();
        eprintln!(
            "[{label}] Captured {} H.264 packets in 1.6s ({} bytes, IDR indices={:?}, SPS={}B, PPS={}B)",
            packets.len(),
            total_bytes,
            keyframe_indices,
            vcfg.sps.len(),
            vcfg.pps.len()
        );
        assert!(
            packets.len() >= 40,
            "[{label}] expected >= 40 frames in 1.6s at 60fps, got {}",
            packets.len()
        );
        assert!(
            keyframe_indices.len() >= 2,
            "[{label}] expected at least 2 IDR keyframes in 1.6s with 1s GOP, got {:?}",
            keyframe_indices
        );
        assert_eq!(
            keyframe_indices[0], 0,
            "[{label}] first encoded frame must be an IDR keyframe"
        );

        let mut prev_pts = -1i64;
        for pkt in packets.iter() {
            assert!(!pkt.data.is_empty());
            assert!(pkt.pts_100ns > prev_pts, "PTS must be strictly monotonic");
            assert_eq!(pkt.dts_100ns, pkt.pts_100ns, "DTS should equal PTS (no B-frames)");
            assert!(pkt.duration_100ns > 0);
            let info = analyze_h264_access_unit(&pkt.data);
            assert_eq!(
                pkt.is_keyframe, info.is_keyframe,
                "packet is_keyframe flag must match IDR NALU presence"
            );
            prev_pts = pkt.pts_100ns;
        }
    }

    #[test]
    fn dxgi_hw_nvenc_captures_real_h264_idr_frames() {
        let _ = env_logger::Builder::from_env(
            env_logger::Env::default().default_filter_or("info"),
        )
        .is_test(true)
        .try_init();

        let cfg = VideoConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_bps: 18_000_000,
            gop_secs: 1,
            monitor_index: 0,
            prefer_hardware: true,
        };
        let sink = Arc::new(TestSink::default());
        let clock = MediaClock::new();
        let running = Arc::new(AtomicBool::new(true));

        let handle = spawn_video_pipeline(cfg, sink.clone(), clock, running.clone())
            .expect("spawn_video_pipeline should succeed on GTX 1660 Windows 11");

        eprintln!(
            "[Adaptive] Active backend='{}', encoder='{}' (hardware={}, zero_copy_d3d11={})",
            handle.capture_backend(),
            handle.encoder_name(),
            handle.is_hardware(),
            handle.uses_zero_copy_d3d11()
        );
        assert!(handle.is_hardware(), "expected hardware H.264 MFT (NVENC)");
        assert!(
            handle.uses_zero_copy_d3d11(),
            "expected zero-copy IMFDXGIDeviceManager pipeline"
        );

        std::thread::sleep(Duration::from_millis(1600));
        running.store(false, Ordering::Relaxed);
        handle.join().expect("video pipeline join should succeed cleanly");

        let vcfg = sink
            .video_config
            .lock()
            .clone()
            .expect("VideoCodecConfig (SPS/PPS) should be extracted");
        verify_captured_stream("Adaptive", &sink, &vcfg);
    }

    #[test]
    fn wgc_hw_nvenc_captures_real_h264_idr_frames() {
        let _ = env_logger::Builder::from_env(
            env_logger::Env::default().default_filter_or("info"),
        )
        .is_test(true)
        .try_init();

        let cfg = VideoConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_bps: 18_000_000,
            gop_secs: 1,
            monitor_index: 0,
            prefer_hardware: true,
        };
        let sink = Arc::new(TestSink::default());
        let clock = MediaClock::new();
        let running = Arc::new(AtomicBool::new(true));

        let border_disabled = Arc::new(AtomicBool::new(false));
        let border_flag = border_disabled.clone();

        let handle = spawn_video_pipeline_with_factory(
            cfg,
            sink.clone(),
            clock,
            running.clone(),
            move || {
                let wgc = WgcMonitorCapture::new(0)?;
                border_flag.store(wgc.is_border_disabled(), Ordering::Relaxed);
                Ok(wgc)
            },
        )
        .expect("WGC + NVENC pipeline should initialize cleanly on Windows 11");

        eprintln!(
            "[WGC] Active backend='{}', borderless={}, encoder='{}' (hardware={}, zero_copy_d3d11={})",
            handle.capture_backend(),
            border_disabled.load(Ordering::Relaxed),
            handle.encoder_name(),
            handle.is_hardware(),
            handle.uses_zero_copy_d3d11()
        );
        assert_eq!(handle.capture_backend(), "Windows.Graphics.Capture (WGC)");
        assert!(
            border_disabled.load(Ordering::Relaxed),
            "SetIsBorderRequired(false) should succeed on Windows 11"
        );
        assert!(handle.is_hardware(), "expected hardware H.264 MFT (NVENC)");
        assert!(
            handle.uses_zero_copy_d3d11(),
            "expected zero-copy IMFDXGIDeviceManager pipeline"
        );

        std::thread::sleep(Duration::from_millis(1600));
        running.store(false, Ordering::Relaxed);
        handle.join().expect("WGC video pipeline join should succeed cleanly");

        let vcfg = sink
            .video_config
            .lock()
            .clone()
            .expect("VideoCodecConfig (SPS/PPS) should be extracted");
        verify_captured_stream("WGC", &sink, &vcfg);
    }
}
