pub mod encoder;
pub mod loopback;
pub mod mic;

use crate::config::{AudioConfig, AudioSourceKind, AudioTrackConfig};
use crate::types::{AudioCodecConfig, MediaClock, PacketSink};
use anyhow::{Context, Result};
use crossbeam_channel::bounded;
use encoder::MfAacEncoder;
use log::{error, info, warn};
use loopback::{AudioCaptureSource, SilenceAlignedFramer, WasapiLoopbackSource};
use mic::WasapiMicSource;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

/// RAII COM initializer for worker threads. Calls `CoUninitialize` only if this
/// guard actually initialized COM (i.e. not when `RPC_E_CHANGED_MODE` was returned).
pub(crate) struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    pub(crate) fn init_mta() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(windows::core::Error::from(hr)).context("CoInitializeEx(COINIT_MULTITHREADED) failed")
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// Handle owning all spawned audio capture + AAC encoding worker threads.
pub struct AudioPipelineHandle {
    tracks: Vec<AudioCodecConfig>,
    threads: Vec<JoinHandle<()>>,
}

impl AudioPipelineHandle {
    /// Returns the codec configs of all active audio tracks started by this pipeline.
    pub fn active_tracks(&self) -> &[AudioCodecConfig] {
        &self.tracks
    }

    /// Number of running audio capture tracks.
    pub fn track_count(&self) -> usize {
        self.tracks.len()
    }

    /// Wait for all audio capture threads to exit after `running` is cleared.
    pub fn join(self) {
        for handle in self.threads {
            let _ = handle.join();
        }
    }
}

/// Maximum buffered microphone audio duration in milliseconds before oldest
/// samples are dropped to keep mixing latency tight and memory bounded.
const MIC_QUEUE_MAX_MS: usize = 200;

/// Bounded shared PCM queue carrying captured microphone samples (already in
/// target sample rate and channel layout) to the desktop audio mixing loop.
#[derive(Clone)]
struct MicMixQueue {
    buffer: Arc<Mutex<VecDeque<i16>>>,
    max_samples: usize,
    channels: usize,
    volume: f32,
}

impl MicMixQueue {
    fn new(sample_rate: u32, channels: u16, volume: f32) -> Self {
        let ch = channels.max(1) as usize;
        let max_frames = (sample_rate as usize * MIC_QUEUE_MAX_MS) / 1000;
        let max_samples = max_frames.max(1) * ch;
        Self {
            buffer: Arc::new(Mutex::new(VecDeque::with_capacity(max_samples))),
            max_samples,
            channels: ch,
            volume,
        }
    }

    fn push_samples(&self, samples: &[i16]) {
        if samples.is_empty() {
            return;
        }
        let mut q = self.buffer.lock();
        if samples.len() >= self.max_samples {
            q.clear();
            let keep = (self.max_samples / self.channels) * self.channels;
            let start = samples.len().saturating_sub(keep);
            q.extend(samples[start..].iter().copied());
            return;
        }
        let excess = (q.len() + samples.len()).saturating_sub(self.max_samples);
        if excess > 0 {
            let aligned_drop = excess.div_ceil(self.channels) * self.channels;
            let to_drop = aligned_drop.min(q.len());
            q.drain(..to_drop);
        }
        q.extend(samples.iter().copied());
    }

    fn pop_into(&self, dst: &mut Vec<i16>, max_samples: usize) {
        dst.clear();
        let mut q = self.buffer.lock();
        let take = q.len().min(max_samples);
        if take == 0 {
            return;
        }
        dst.reserve(take);
        for _ in 0..take {
            if let Some(s) = q.pop_front() {
                dst.push(s);
            }
        }
    }

    #[inline]
    fn volume(&self) -> f32 {
        self.volume
    }
}

/// Mix microphone PCM samples into a destination PCM buffer in-place with gain
/// scaling and `i32` saturation clamping to `[i16::MIN, i16::MAX]`.
pub fn mix_pcm_i16_in_place(dst: &mut [i16], mic: &[i16], gain: f32) {
    if dst.is_empty() || mic.is_empty() {
        return;
    }
    let gain = if gain.is_finite() { gain.max(0.0) } else { 0.0 };
    if gain == 0.0 {
        return;
    }
    let len = dst.len().min(mic.len());
    for i in 0..len {
        let scaled = (mic[i] as f32 * gain).round() as i32;
        let mixed = (dst[i] as i32).saturating_add(scaled);
        dst[i] = mixed.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
    }
}

/// Spawn capture + AAC-LC encoding pipelines for all enabled audio tracks in `config`.
///
/// Each active track runs on its own lightweight OS thread, publishes its
/// `AudioCodecConfig` immediately to `sink`, and pushes `EncodedAudioPacket`s stamped
/// against the shared `clock` until `running` becomes `false`.
pub fn spawn_audio_pipelines(
    config: AudioConfig,
    sink: Arc<dyn PacketSink>,
    clock: MediaClock,
    running: Arc<AtomicBool>,
) -> Result<AudioPipelineHandle> {
    if !config.enabled {
        info!("Audio capture disabled in configuration");
        return Ok(AudioPipelineHandle {
            tracks: Vec::new(),
            threads: Vec::new(),
        });
    }

    let mut active_tracks = Vec::new();
    let mut threads = Vec::new();

    let has_desktop_track = config
        .tracks
        .iter()
        .any(|t| t.enabled && t.source == AudioSourceKind::DesktopLoopback);

    // Optional microphone capture thread mixed in real time into Desktop Audio (Track 0).
    let mut mic_queue_for_desktop: Option<MicMixQueue> = None;
    let mic_stop = Arc::new(AtomicBool::new(true));

    if config.mic_enabled && has_desktop_track {
        let queue = MicMixQueue::new(config.sample_rate, config.channels, config.mic_volume);
        let thread_queue = queue.clone();
        let mic_device_id = config.mic_device_id.clone();
        let mic_clock = clock.clone();
        let mic_running = Arc::clone(&running);
        let mic_local_stop = Arc::clone(&mic_stop);
        let sample_rate = config.sample_rate;
        let channels = config.channels;
        let (mic_init_tx, mic_init_rx) = bounded::<Result<()>>(1);

        match thread::Builder::new()
            .name("kripp-audio-mic".to_string())
            .spawn(move || {
                run_mic_capture_thread(
                    mic_device_id,
                    sample_rate,
                    channels,
                    mic_clock,
                    mic_running,
                    mic_local_stop,
                    thread_queue,
                    mic_init_tx,
                );
            }) {
            Ok(mic_handle) => match mic_init_rx.recv() {
                Ok(Ok(())) => {
                    info!(
                        "Microphone mixing enabled (volume={:.2}, device={})",
                        config.mic_volume,
                        config.mic_device_id.as_deref().unwrap_or("<default>")
                    );
                    mic_queue_for_desktop = Some(queue);
                    threads.push(mic_handle);
                }
                Ok(Err(e)) => {
                    let _ = mic_handle.join();
                    warn!(
                        "Microphone capture unavailable ({e:#}); continuing with Desktop Audio only"
                    );
                }
                Err(_) => {
                    let _ = mic_handle.join();
                    warn!(
                        "Microphone capture thread exited during initialization; continuing with Desktop Audio only"
                    );
                }
            },
            Err(e) => {
                warn!(
                    "Failed to spawn microphone capture thread ({e}); continuing with Desktop Audio only"
                );
            }
        }
    }

    for track in config.tracks.iter().filter(|t| t.enabled).cloned() {
        match track.source {
            AudioSourceKind::DesktopLoopback => {
                let (init_tx, init_rx) = bounded::<Result<AudioCodecConfig>>(1);
                let track_sink = Arc::clone(&sink);
                let track_clock = clock.clone();
                let track_running = Arc::clone(&running);
                let sample_rate = config.sample_rate;
                let channels = config.channels;
                let bitrate_bps = config.bitrate_bps;
                let thread_name = format!("kripp-audio-t{}", track.track_id);
                let track_mic = mic_queue_for_desktop.take();

                let handle = thread::Builder::new()
                    .name(thread_name)
                    .spawn(move || {
                        run_desktop_loopback_thread(
                            track,
                            sample_rate,
                            channels,
                            bitrate_bps,
                            track_sink,
                            track_clock,
                            track_running,
                            track_mic,
                            init_tx,
                        );
                    })
                    .context("failed to spawn audio capture thread");

                let handle = match handle {
                    Ok(h) => h,
                    Err(e) => {
                        mic_stop.store(false, Ordering::Relaxed);
                        for t in threads {
                            let _ = t.join();
                        }
                        return Err(e);
                    }
                };

                match init_rx.recv() {
                    Ok(Ok(codec_cfg)) => {
                        active_tracks.push(codec_cfg);
                        threads.push(handle);
                    }
                    Ok(Err(e)) => {
                        let _ = handle.join();
                        mic_stop.store(false, Ordering::Relaxed);
                        for t in threads {
                            let _ = t.join();
                        }
                        return Err(e);
                    }
                    Err(_) => {
                        let _ = handle.join();
                        mic_stop.store(false, Ordering::Relaxed);
                        for t in threads {
                            let _ = t.join();
                        }
                        anyhow::bail!("audio worker thread exited before completing initialization");
                    }
                }
            }
            AudioSourceKind::Microphone | AudioSourceKind::ProcessLoopback => {
                warn!(
                    "Audio track {} ({}) uses source {:?}, which is reserved for a future release; skipping",
                    track.track_id, track.name, track.source
                );
            }
        }
    }

    Ok(AudioPipelineHandle {
        tracks: active_tracks,
        threads,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_mic_capture_thread(
    device_id: Option<String>,
    sample_rate: u32,
    channels: u16,
    clock: MediaClock,
    running: Arc<AtomicBool>,
    local_running: Arc<AtomicBool>,
    queue: MicMixQueue,
    init_tx: crossbeam_channel::Sender<Result<()>>,
) {
    let _com = match ComGuard::init_mta() {
        Ok(g) => g,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };

    let mut source = match WasapiMicSource::open(device_id, sample_rate, channels, clock) {
        Ok(s) => s,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };

    let _ = init_tx.send(Ok(()));

    const READ_TIMEOUT_MS: u32 = 10;
    while running.load(Ordering::Relaxed) && local_running.load(Ordering::Relaxed) {
        match source.read_pcm(READ_TIMEOUT_MS) {
            Ok(Some(chunk)) => {
                queue.push_samples(&chunk.samples);
            }
            Ok(None) => {}
            Err(e) => {
                warn!("Microphone capture stopped with error: {e:#}");
                break;
            }
        }
    }

    info!("Microphone capture thread stopped cleanly");
}

#[allow(clippy::too_many_arguments)]
fn run_desktop_loopback_thread(
    track: AudioTrackConfig,
    sample_rate: u32,
    channels: u16,
    bitrate_bps: u32,
    sink: Arc<dyn PacketSink>,
    clock: MediaClock,
    running: Arc<AtomicBool>,
    mic_queue: Option<MicMixQueue>,
    init_tx: crossbeam_channel::Sender<Result<AudioCodecConfig>>,
) {
    let _com = match ComGuard::init_mta() {
        Ok(g) => g,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };

    let mut source = match WasapiLoopbackSource::open_default(
        track.track_id,
        track.name.clone(),
        sample_rate,
        channels,
        clock.clone(),
    ) {
        Ok(s) => s,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };

    let mut encoder = match MfAacEncoder::new(
        track.track_id,
        track.name.clone(),
        sample_rate,
        channels,
        bitrate_bps,
    ) {
        Ok(enc) => enc,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };

    let codec_cfg = encoder.codec_config().clone();
    sink.set_audio_config(codec_cfg.clone());
    let _ = init_tx.send(Ok(codec_cfg));

    if let Err(e) = run_audio_source_pipeline_with_mixer(
        &mut source,
        &mut encoder,
        &*sink,
        &clock,
        &running,
        mic_queue.as_ref(),
    ) {
        error!(
            "Audio pipeline for track {} ({}) stopped with error: {e:#}",
            track.track_id, track.name
        );
    }
}

/// Core capture -> silence-aligned framing -> AAC encoding -> `PacketSink` loop.
///
/// Generic over any `AudioCaptureSource` so Desktop WASAPI loopback, future microphone
/// capture, future per-process loopback, and unit-test sources all share identical
/// timestamp alignment and encoding logic.
pub fn run_audio_source_pipeline<S: AudioCaptureSource>(
    source: &mut S,
    encoder: &mut MfAacEncoder,
    sink: &dyn PacketSink,
    clock: &MediaClock,
    running: &AtomicBool,
) -> Result<()> {
    run_audio_source_pipeline_with_mixer(source, encoder, sink, clock, running, None)
}

fn run_audio_source_pipeline_with_mixer<S: AudioCaptureSource>(
    source: &mut S,
    encoder: &mut MfAacEncoder,
    sink: &dyn PacketSink,
    clock: &MediaClock,
    running: &AtomicBool,
    mic_queue: Option<&MicMixQueue>,
) -> Result<()> {
    let origin_pts = clock.now_100ns();
    let mut framer = SilenceAlignedFramer::new(source.sample_rate(), source.channels(), origin_pts);
    let mut mic_scratch: Vec<i16> = Vec::new();
    const READ_TIMEOUT_MS: u32 = 10;

    while running.load(Ordering::Relaxed) {
        let blocks = match source.read_pcm(READ_TIMEOUT_MS)? {
            Some(chunk) => framer.push_live_chunk(&chunk),
            None => framer.poll_silence(clock.now_100ns()),
        };

        for mut block in blocks {
            if let Some(mic) = mic_queue {
                mic.pop_into(&mut mic_scratch, block.samples.len());
                mix_pcm_i16_in_place(&mut block.samples, &mic_scratch, mic.volume());
            }
            let packets =
                encoder.encode(&block.samples, block.pts_100ns, block.duration_100ns)?;
            for pkt in packets {
                sink.push_audio(pkt);
            }
        }
    }

    // Flush any remaining partial PCM block and drain encoder cleanly on shutdown.
    for mut block in framer.flush() {
        if let Some(mic) = mic_queue {
            mic.pop_into(&mut mic_scratch, block.samples.len());
            mix_pcm_i16_in_place(&mut block.samples, &mic_scratch, mic.volume());
        }
        if let Ok(packets) = encoder.encode(&block.samples, block.pts_100ns, block.duration_100ns) {
            for pkt in packets {
                sink.push_audio(pkt);
            }
        }
    }
    if let Ok(tail_packets) = encoder.flush() {
        for pkt in tail_packets {
            sink.push_audio(pkt);
        }
    }

    info!(
        "Audio capture pipeline stopped cleanly for track {} ({})",
        source.track_id(),
        source.name()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::encoder::{
        build_aac_lc_audio_specific_config, extract_asc_from_mf_user_data,
        normalize_mf_aac_bitrate_bps,
    };
    use crate::audio::loopback::{
        convert_f32_slice_to_i16, float32_to_i16, frames_to_100ns, LinearResampler, PcmChunk,
        AAC_FRAME_SAMPLES,
    };
    use crate::types::{
        EncodedAudioPacket, EncodedVideoPacket, VideoCodecConfig, TICKS_PER_MS, TICKS_PER_SEC,
    };
    use parking_lot::Mutex;
    use std::f32::consts::TAU;
    use std::time::Duration;

    #[test]
    fn float32_to_i16_clamps_and_scales_correctly() {
        assert_eq!(float32_to_i16(0.0), 0);
        assert_eq!(float32_to_i16(1.0), 32767);
        assert_eq!(float32_to_i16(-1.0), -32768);
        assert_eq!(float32_to_i16(1.5), 32767);
        assert_eq!(float32_to_i16(-2.5), -32768);
        assert_eq!(float32_to_i16(0.5), 16384);
        assert_eq!(float32_to_i16(-0.5), -16384);
        assert_eq!(float32_to_i16(f32::NAN), 0);
        assert_eq!(float32_to_i16(f32::INFINITY), 0);
        assert_eq!(float32_to_i16(f32::NEG_INFINITY), 0);

        let mut out = Vec::new();
        convert_f32_slice_to_i16(&[-1.0, 0.0, 0.25, 1.0], &mut out);
        assert_eq!(out, vec![-32768, 0, 8192, 32767]);
    }

    #[test]
    fn linear_resampler_44100_to_48000_preserves_rate_and_continuity() {
        let mut resampler = LinearResampler::new(44_100, 48_000, 2);
        let mut out = Vec::new();

        // Feed 1 second of 44.1kHz stereo in small 10ms chunks (441 frames each) to test
        // stateful phase continuity across chunk boundaries.
        let total_in_frames = 44_100usize;
        let chunk_frames = 441usize;
        let mut sample_idx = 0usize;
        for _ in 0..(total_in_frames / chunk_frames) {
            let mut chunk = Vec::with_capacity(chunk_frames * 2);
            for _ in 0..chunk_frames {
                let t = sample_idx as f32 / 44_100.0;
                let s = (TAU * 440.0 * t).sin() * 0.5;
                chunk.push(s);
                chunk.push(-s);
                sample_idx += 1;
            }
            resampler.process_f32_to_i16(&chunk, &mut out);
        }

        let out_frames = out.len() / 2;
        // Expect ~48,000 frames (within +/- 4 frames for boundary phase state).
        assert!(
            (out_frames as isize - 48_000).abs() <= 4,
            "expected ~48000 resampled frames, got {out_frames}"
        );

        // Verify left/right anti-symmetry preserved cleanly without clicks/NaNs.
        for pair in out.chunks_exact(2).skip(10).take(1000) {
            assert!(
                (pair[0] as i32 + pair[1] as i32).abs() <= 2,
                "stereo phase mismatch: {:?}",
                pair
            );
        }
    }

    #[test]
    fn silence_framer_injects_aligned_silence_and_resumes_cleanly() {
        let sample_rate = 48_000u32;
        let channels = 2u16;
        let origin = 1_000_000i64; // 100ms
        let mut framer = SilenceAlignedFramer::new(sample_rate, channels, origin);

        // 1. Simulate 1 second of complete WASAPI silence (poll_silence every 10ms).
        let mut blocks = Vec::new();
        for step in 1..=100 {
            let now = origin + step * 10 * TICKS_PER_MS;
            blocks.extend(framer.poll_silence(now));
        }

        // At 1000ms with 20ms cushion => ~980ms emitted => ~45 blocks of 1024 samples (21.33ms each).
        assert!(
            blocks.len() >= 44 && blocks.len() <= 47,
            "expected ~45-46 silence blocks over 1s, got {}",
            blocks.len()
        );

        // All samples in silent blocks must be 0, and timestamps must be strictly monotonic
        // and contiguous (next.pts == prev.pts + prev.duration).
        for (i, b) in blocks.iter().enumerate() {
            assert_eq!(b.samples.len(), AAC_FRAME_SAMPLES * channels as usize);
            assert!(b.samples.iter().all(|&s| s == 0));
            if i > 0 {
                assert_eq!(
                    b.pts_100ns,
                    blocks[i - 1].pts_100ns + blocks[i - 1].duration_100ns
                );
            } else {
                assert_eq!(b.pts_100ns, origin);
            }
        }

        // 2. Now simulate real audio resuming right after the 1s silence (480 frames = 10ms chunks).
        let mut live_blocks = Vec::new();
        for step in 101..=120 {
            let now = origin + step * 10 * TICKS_PER_MS;
            let chunk = PcmChunk {
                capture_pts_100ns: now,
                samples: vec![1234i16; 480 * channels as usize],
            };
            live_blocks.extend(framer.push_live_chunk(&chunk));
        }

        assert!(!live_blocks.is_empty());
        // First live block must continue seamlessly from the last silent block's timestamp.
        let last_silent = blocks.last().unwrap();
        assert_eq!(
            live_blocks[0].pts_100ns,
            last_silent.pts_100ns + last_silent.duration_100ns
        );
        // Active audio samples must appear in the resumed blocks.
        assert!(live_blocks
            .iter()
            .any(|b| b.samples.iter().any(|&s| s == 1234)));

        // Final timeline position should be tightly aligned with wall clock (1200ms).
        let end_wall = origin + 1200 * TICKS_PER_MS;
        let drift_ms = (end_wall - framer.timeline_pts_100ns()).abs() / TICKS_PER_MS;
        assert!(
            drift_ms <= 45,
            "timeline drifted by {drift_ms}ms after silence -> live transition"
        );
    }

    #[test]
    fn silence_framer_fills_large_gap_when_live_chunk_arrives_late() {
        let mut framer = SilenceAlignedFramer::new(48_000, 2, 0);

        // Initial 10ms live chunk at t=10ms.
        let _ = framer.push_live_chunk(&PcmChunk {
            capture_pts_100ns: 10 * TICKS_PER_MS,
            samples: vec![500; 480 * 2],
        });

        // Next live chunk arrives 500ms later (e.g., WASAPI paused during silence without poll_silence).
        let blocks = framer.push_live_chunk(&PcmChunk {
            capture_pts_100ns: 510 * TICKS_PER_MS,
            samples: vec![900; 480 * 2],
        });

        // Should have bridged the ~500ms gap (~23 blocks of 1024 samples).
        assert!(
            blocks.len() >= 22 && blocks.len() <= 25,
            "expected ~23 gap-filled blocks, got {}",
            blocks.len()
        );
        let drift_ms = (510 * TICKS_PER_MS - framer.timeline_pts_100ns()).abs() / TICKS_PER_MS;
        assert!(drift_ms <= 2, "expected tight resync after gap, drift={drift_ms}ms");
    }

    #[test]
    fn audio_specific_config_helpers_match_iso_14496_3() {
        // AAC-LC (2), 48kHz (idx 3), stereo (2) => 0x11, 0x90
        assert_eq!(build_aac_lc_audio_specific_config(48_000, 2), vec![0x11, 0x90]);
        // AAC-LC (2), 44.1kHz (idx 4), stereo (2) => 0x12, 0x10
        assert_eq!(build_aac_lc_audio_specific_config(44_100, 2), vec![0x12, 0x10]);

        // MF_MT_USER_DATA: 12-byte HEAACWAVEINFO prefix + 2-byte ASC
        let mut user_data = vec![0u8; 12];
        user_data.extend_from_slice(&[0x11, 0x90]);
        assert_eq!(
            extract_asc_from_mf_user_data(&user_data),
            Some(vec![0x11, 0x90])
        );
        assert_eq!(extract_asc_from_mf_user_data(&[0u8; 12]), None);

        assert_eq!(normalize_mf_aac_bitrate_bps(192_000), 192_000);
        assert_eq!(normalize_mf_aac_bitrate_bps(256_000), 192_000);
        assert_eq!(normalize_mf_aac_bitrate_bps(64_000), 96_000);
        assert_eq!(normalize_mf_aac_bitrate_bps(130_000), 128_000);
    }

    #[test]
    fn mf_aac_encoder_smoke_test_1s_sine_and_silence() {
        let _com = ComGuard::init_mta().expect("COM init failed");
        let sample_rate = 48_000u32;
        let channels = 2u16;
        let mut encoder = MfAacEncoder::new(
            0,
            "Desktop Audio".to_string(),
            sample_rate,
            channels,
            192_000,
        )
        .expect("MfAacEncoder::new failed");

        let cfg = encoder.codec_config().clone();
        assert_eq!(cfg.track_id, 0);
        assert_eq!(cfg.sample_rate, 48_000);
        assert_eq!(cfg.channels, 2);
        assert!(
            cfg.audio_specific_config.len() >= 2,
            "AudioSpecificConfig too short: {:02x?}",
            cfg.audio_specific_config
        );
        // ISO/IEC 14496-3 AAC-LC 48kHz stereo starts with [0x11, 0x90]
        assert_eq!(
            &cfg.audio_specific_config[..2],
            &[0x11, 0x90],
            "unexpected ASC from MF AAC MFT: {:02x?}",
            cfg.audio_specific_config
        );

        // Feed 0.5s of 440Hz stereo sine + 0.5s of silence = 1.0s total (48000 frames),
        // starting at a non-zero MediaClock offset (5.0s) to verify PTS preservation.
        let origin_pts = 5 * TICKS_PER_SEC;
        let mut all_packets = Vec::new();
        let total_blocks = 47usize; // 47 * 1024 = 48,128 samples (~1.0027s)
        let mut sample_cursor = 0u64;

        for block_idx in 0..total_blocks {
            let mut pcm = Vec::with_capacity(AAC_FRAME_SAMPLES * channels as usize);
            let is_sine = block_idx < 24;
            for f in 0..AAC_FRAME_SAMPLES {
                let sample = if is_sine {
                    let t = (sample_cursor + f as u64) as f32 / sample_rate as f32;
                    float32_to_i16((TAU * 440.0 * t).sin() * 0.4)
                } else {
                    0i16
                };
                pcm.push(sample);
                pcm.push(sample);
            }
            let pts = origin_pts + frames_to_100ns(sample_cursor, sample_rate);
            let next_pts =
                origin_pts + frames_to_100ns(sample_cursor + AAC_FRAME_SAMPLES as u64, sample_rate);
            let dur = next_pts - pts;
            sample_cursor += AAC_FRAME_SAMPLES as u64;

            let pkts = encoder.encode(&pcm, pts, dur).expect("encode failed");
            all_packets.extend(pkts);
        }

        let tail = encoder.flush().expect("flush failed");
        all_packets.extend(tail);

        eprintln!(
            "MF AAC smoke test: ASC={:02x?}, packets={}, first_pts={}ms, last_pts={}ms",
            cfg.audio_specific_config,
            all_packets.len(),
            all_packets[0].pts_100ns / TICKS_PER_MS,
            all_packets.last().unwrap().pts_100ns / TICKS_PER_MS,
        );

        assert!(
            all_packets.len() >= 45 && all_packets.len() <= 52,
            "expected ~47-49 AAC packets for 1s of 48kHz PCM, got {}",
            all_packets.len()
        );

        // Verify MF AAC MFT preserves the MediaClock epoch (within +/- 50ms of origin_pts).
        assert!(
            (all_packets[0].pts_100ns - origin_pts).abs() <= 50 * TICKS_PER_MS,
            "first AAC packet PTS {} did not preserve MediaClock origin {}",
            all_packets[0].pts_100ns,
            origin_pts
        );

        // Verify valid raw AAC payloads and monotonic timestamps.
        let mut prev_pts = i64::MIN;
        for (i, pkt) in all_packets.iter().enumerate() {
            assert_eq!(pkt.track_id, 0);
            assert!(!pkt.data.is_empty(), "empty AAC packet at index {i}");
            assert!(pkt.duration_100ns > 0);
            assert!(
                pkt.pts_100ns >= prev_pts,
                "non-monotonic AAC PTS at index {i}: {} < {}",
                pkt.pts_100ns,
                prev_pts
            );
            // Raw AAC frames (payload type 0) must NOT carry 7-byte ADTS sync headers (0xFFFx)
            if pkt.data.len() >= 2 {
                assert!(
                    !(pkt.data[0] == 0xFF && (pkt.data[1] & 0xF0) == 0xF0),
                    "packet {i} unexpectedly starts with ADTS syncword: {:02x?}",
                    &pkt.data[..pkt.data.len().min(8)]
                );
            }
            prev_pts = pkt.pts_100ns;
        }

        let span = all_packets.last().unwrap().pts_100ns + all_packets.last().unwrap().duration_100ns
            - all_packets.first().unwrap().pts_100ns;
        assert!(
            span >= 900 * TICKS_PER_MS && span <= 1_200 * TICKS_PER_MS,
            "expected ~1s AAC duration span, got {} ms",
            span / TICKS_PER_MS
        );
    }

    struct TestSink {
        configs: Mutex<Vec<AudioCodecConfig>>,
        packets: Mutex<Vec<EncodedAudioPacket>>,
    }

    impl TestSink {
        fn new() -> Self {
            Self {
                configs: Mutex::new(Vec::new()),
                packets: Mutex::new(Vec::new()),
            }
        }
    }

    impl PacketSink for TestSink {
        fn set_video_config(&self, _config: VideoCodecConfig) {}
        fn push_video(&self, _packet: EncodedVideoPacket) {}
        fn set_audio_config(&self, config: AudioCodecConfig) {
            self.configs.lock().push(config);
        }
        fn push_audio(&self, packet: EncodedAudioPacket) {
            self.packets.lock().push(packet);
        }
    }

    struct MockSilentThenToneSource {
        track_id: u8,
        name: String,
        clock: MediaClock,
        calls: usize,
    }

    impl AudioCaptureSource for MockSilentThenToneSource {
        fn track_id(&self) -> u8 {
            self.track_id
        }
        fn name(&self) -> &str {
            &self.name
        }
        fn sample_rate(&self) -> u32 {
            48_000
        }
        fn channels(&self) -> u16 {
            2
        }
        fn read_pcm(&mut self, timeout_ms: u32) -> Result<Option<PcmChunk>> {
            thread::sleep(Duration::from_millis(timeout_ms.min(10) as u64));
            self.calls += 1;
            if self.calls <= 8 {
                // Simulate initial WASAPI silence (no packets emitted)
                Ok(None)
            } else {
                // Emit 10ms of 48kHz stereo tone
                let mut samples = Vec::with_capacity(480 * 2);
                for i in 0..480 {
                    let s = float32_to_i16(((i as f32 / 48_000.0) * TAU * 440.0).sin() * 0.3);
                    samples.push(s);
                    samples.push(s);
                }
                Ok(Some(PcmChunk {
                    capture_pts_100ns: self.clock.now_100ns(),
                    samples,
                }))
            }
        }
    }

    #[test]
    fn pipeline_runs_generic_source_handles_silence_and_shuts_down_cleanly() {
        let _com = ComGuard::init_mta().expect("COM init failed");
        let clock = MediaClock::new();
        let running = Arc::new(AtomicBool::new(true));
        let sink = Arc::new(TestSink::new());

        let mut source = MockSilentThenToneSource {
            track_id: 1,
            name: "Mock Track".to_string(),
            clock: clock.clone(),
            calls: 0,
        };
        let mut encoder = MfAacEncoder::new(1, "Mock Track".to_string(), 48_000, 2, 192_000)
            .expect("encoder init failed");
        sink.set_audio_config(encoder.codec_config().clone());

        let stop_flag = Arc::clone(&running);
        let stopper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(250));
            stop_flag.store(false, Ordering::Relaxed);
        });

        run_audio_source_pipeline(&mut source, &mut encoder, &*sink, &clock, &running)
            .expect("pipeline failed");
        stopper.join().unwrap();

        let configs = sink.configs.lock();
        let packets = sink.packets.lock();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].track_id, 1);
        assert!(
            packets.len() >= 8,
            "expected >= 8 AAC packets over ~250ms, got {}",
            packets.len()
        );
        assert!(packets.iter().all(|p| p.track_id == 1 && !p.data.is_empty()));
        assert!(packets.last().unwrap().pts_100ns >= packets.first().unwrap().pts_100ns);
        let _ = TICKS_PER_SEC;
    }

    #[test]
    fn spawn_audio_pipelines_live_wasapi_loopback_smoke_test() {
        let clock = MediaClock::new();
        // Offset the clock slightly to verify live WASAPI timestamps align to MediaClock.
        thread::sleep(Duration::from_millis(50));
        let start_pts = clock.now_100ns();

        let running = Arc::new(AtomicBool::new(true));
        let sink = Arc::new(TestSink::new());
        let cfg = AudioConfig::default();

        let handle = spawn_audio_pipelines(cfg, Arc::clone(&sink) as Arc<dyn PacketSink>, clock.clone(), Arc::clone(&running))
            .expect("spawn_audio_pipelines failed on default Windows render device");

        assert_eq!(handle.track_count(), 1);
        assert_eq!(handle.active_tracks()[0].track_id, 0);
        assert_eq!(handle.active_tracks()[0].name, "Desktop Audio");

        thread::sleep(Duration::from_millis(350));
        running.store(false, Ordering::Relaxed);
        handle.join();
        let end_pts = clock.now_100ns();

        let configs = sink.configs.lock();
        let packets = sink.packets.lock();
        assert_eq!(configs.len(), 1);
        assert_eq!(&configs[0].audio_specific_config[..2], &[0x11, 0x90]);
        eprintln!(
            "Live WASAPI loopback test: ASC={:02x?}, packets={}, start={}ms, first_pkt={}ms, last_pkt={}ms, end={}ms",
            configs[0].audio_specific_config,
            packets.len(),
            start_pts / TICKS_PER_MS,
            packets.first().map(|p| p.pts_100ns / TICKS_PER_MS).unwrap_or(-1),
            packets.last().map(|p| p.pts_100ns / TICKS_PER_MS).unwrap_or(-1),
            end_pts / TICKS_PER_MS,
        );
        // Even if the desktop is completely silent, silence injection must produce ~12-18 AAC packets over 350ms.
        assert!(
            packets.len() >= 10,
            "expected >= 10 AAC packets from live WASAPI loopback over 350ms (including silence), got {}",
            packets.len()
        );
        let first_pts = packets.first().unwrap().pts_100ns;
        let last_pts = packets.last().unwrap().pts_100ns;
        assert!(
            (first_pts - start_pts).abs() <= 100 * TICKS_PER_MS,
            "first live packet PTS {}ms drifted too far from start {}ms",
            first_pts / TICKS_PER_MS,
            start_pts / TICKS_PER_MS
        );
        assert!(last_pts >= first_pts);
        assert!(last_pts <= end_pts + 100 * TICKS_PER_MS);
    }

    #[test]
    fn mix_pcm_i16_in_place_scales_gain_clamps_and_handles_empty() {
        // 1. Empty mic buffer is a no-op.
        let mut dst = vec![1000i16, -2000, 32767, -32768];
        let orig = dst.clone();
        mix_pcm_i16_in_place(&mut dst, &[], 1.0);
        assert_eq!(dst, orig);

        // 2. Unity gain + positive/negative saturation clamping.
        let mut dst = vec![20_000i16, -20_000, 1_000, -500];
        let mic = vec![20_000i16, -20_000, 500, -250];
        mix_pcm_i16_in_place(&mut dst, &mic, 1.0);
        assert_eq!(dst, vec![i16::MAX, i16::MIN, 1_500, -750]);

        // 3. Fractional and >1.0 gain scaling with clamping.
        let mut dst = vec![1_000i16, -1_000, 0, 0];
        let mic = vec![2_000i16, -2_000, 25_000, -25_000];
        mix_pcm_i16_in_place(&mut dst, &mic, 0.5);
        assert_eq!(dst, vec![2_000, -2_000, 12_500, -12_500]);

        let mut dst = vec![0i16, 0];
        let mic = vec![25_000i16, -25_000];
        mix_pcm_i16_in_place(&mut dst, &mic, 2.0);
        assert_eq!(dst, vec![i16::MAX, i16::MIN]);

        // 4. Zero / NaN gain is a no-op; shorter mic only mixes available prefix.
        let mut dst = vec![100i16, 200, 300, 400];
        mix_pcm_i16_in_place(&mut dst, &[500, 500], 0.0);
        assert_eq!(dst, vec![100, 200, 300, 400]);
        mix_pcm_i16_in_place(&mut dst, &[500, 500], f32::NAN);
        assert_eq!(dst, vec![100, 200, 300, 400]);

        mix_pcm_i16_in_place(&mut dst, &[50, -50], 1.0);
        assert_eq!(dst, vec![150, 150, 300, 400]);
    }

    #[test]
    fn mic_mix_queue_enforces_200ms_bound_and_channel_alignment() {
        let queue = MicMixQueue::new(48_000, 2, 1.0);
        // 200ms at 48kHz stereo = 9600 frames = 19200 i16 samples.
        assert_eq!(queue.max_samples, 19_200);

        // Push 300ms of tagged stereo samples (frames 0..14400).
        let mut big = Vec::with_capacity(14_400 * 2);
        for f in 0..14_400i16 {
            big.push(f);
            big.push(-f);
        }
        queue.push_samples(&big);

        let mut popped = Vec::new();
        queue.pop_into(&mut popped, 100_000);
        assert_eq!(popped.len(), 19_200);
        // Must have kept the newest 9600 frames (4800..14400) with stereo L/R alignment intact.
        assert_eq!(popped[0], 4_800);
        assert_eq!(popped[1], -4_800);
        assert_eq!(popped[popped.len() - 2], 14_399);
        assert_eq!(popped[popped.len() - 1], -14_399);
    }
}
