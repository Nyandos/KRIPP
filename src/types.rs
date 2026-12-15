use std::sync::Arc;
use std::time::Instant;

/// 100-nanosecond ticks per second (Media Foundation reference time scale).
pub const TICKS_PER_SEC: i64 = 10_000_000;

/// 100-nanosecond ticks per millisecond.
pub const TICKS_PER_MS: i64 = 10_000;

/// Shared monotonic clock used by both video and audio pipelines so all packet
/// timestamps (`pts_100ns`, `dts_100ns`) live in the exact same 100ns epoch.
#[derive(Debug, Clone)]
pub struct MediaClock {
    origin: Instant,
}

impl MediaClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }

    /// Elapsed time since clock creation in 100-nanosecond units.
    #[inline]
    pub fn now_100ns(&self) -> i64 {
        let d = self.origin.elapsed();
        (d.as_secs() as i64)
            .saturating_mul(TICKS_PER_SEC)
            .saturating_add((d.subsec_nanos() / 100) as i64)
    }
}

impl Default for MediaClock {
    fn default() -> Self {
        Self::new()
    }
}

/// An encoded H.264 video access unit (single frame).
///
/// Format specification:
/// - `data` MUST be in H.264 **Annex-B** byte-stream format (NAL units prefixed with
///   3-byte `0x00 0x00 0x01` or 4-byte `0x00 0x00 0x00 0x01` start codes).
/// - The MP4 muxer converts Annex-B NALUs to 4-byte big-endian length-prefixed AVCC
///   samples when writing `mdat`.
/// - `is_keyframe` MUST be `true` when this access unit contains an IDR slice (NAL type 5).
/// - All timestamps and durations are in 100-nanosecond units (`TICKS_PER_SEC = 10_000_000`).
#[derive(Debug, Clone)]
pub struct EncodedVideoPacket {
    pub pts_100ns: i64,
    pub dts_100ns: i64,
    pub duration_100ns: i64,
    pub is_keyframe: bool,
    pub data: Vec<u8>,
}

/// H.264 stream parameters used by the MP4 muxer to build the `avcC` box.
///
/// Format specification:
/// - `sps` and `pps` MUST be raw NAL unit bytes **WITHOUT** Annex-B start codes
///   (i.e. `sps[0] & 0x1F == 7`, `pps[0] & 0x1F == 8`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoCodecConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Raw SPS NAL unit bytes without Annex-B start code.
    pub sps: Vec<u8>,
    /// Raw PPS NAL unit bytes without Annex-B start code.
    pub pps: Vec<u8>,
}

/// An encoded AAC-LC audio frame (typically 1024 PCM samples).
///
/// Format specification:
/// - `data` MUST be a **raw AAC access unit WITHOUT an ADTS header**
///   (matching MF AAC encoder output with `MF_MT_AAC_PAYLOAD_TYPE = 0`).
/// - `track_id` identifies the logical audio track (`0` = Desktop Audio; future
///   tracks such as microphone or per-app capture use distinct `track_id` values).
/// - `pts_100ns` and `duration_100ns` are in 100-nanosecond units (`TICKS_PER_SEC = 10_000_000`).
#[derive(Debug, Clone)]
pub struct EncodedAudioPacket {
    pub track_id: u8,
    pub pts_100ns: i64,
    pub duration_100ns: i64,
    pub data: Vec<u8>,
}

/// AAC track parameters used by the MP4 muxer to build `mp4a` / `esds`.
///
/// Format specification:
/// - `audio_specific_config` is the raw MPEG-4 `AudioSpecificConfig` bytes
///   (typically 2 bytes, e.g. `[0x11, 0x90]` for AAC-LC 48kHz stereo, extracted from
///   the trailing bytes of `MF_MT_USER_DATA` after the 12-byte `HEAACWAVEINFO` prefix).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioCodecConfig {
    pub track_id: u8,
    pub name: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub audio_specific_config: Vec<u8>,
}

/// Immutable snapshot of a single audio track extracted from the replay buffer.
/// Packet timestamps are normalized relative to clip start (`0`).
#[derive(Debug, Clone)]
pub struct AudioTrackSnapshot {
    pub config: AudioCodecConfig,
    pub packets: Vec<EncodedAudioPacket>,
}

/// Immutable snapshot of buffered video + multi-track audio ready for background MP4 writing.
///
/// Video packets always start on an IDR keyframe (`video_packets[0].is_keyframe == true`),
/// and all timestamps are normalized so the clip begins at `0`.
#[derive(Debug, Clone)]
pub struct ClipSnapshot {
    pub video_config: VideoCodecConfig,
    pub video_packets: Vec<EncodedVideoPacket>,
    pub audio_tracks: Vec<AudioTrackSnapshot>,
}

/// Live buffer telemetry for logging and diagnostics.
#[derive(Debug, Clone, Default)]
pub struct BufferStats {
    pub buffered_video_packets: usize,
    pub buffered_video_bytes: usize,
    pub buffered_audio_packets: usize,
    pub buffered_audio_bytes: usize,
    pub buffered_duration_secs: f64,
    pub has_video_config: bool,
    pub audio_track_count: usize,
}

/// Thread-safe destination implemented by `ReplayBuffer` (and test fakes)
/// so video and audio pipelines push encoded packets without coupling to storage.
pub trait PacketSink: Send + Sync {
    fn set_video_config(&self, config: VideoCodecConfig);
    fn push_video(&self, packet: EncodedVideoPacket);
    fn set_audio_config(&self, config: AudioCodecConfig);
    fn push_audio(&self, packet: EncodedAudioPacket);
}

impl<T: PacketSink + ?Sized> PacketSink for Arc<T> {
    fn set_video_config(&self, config: VideoCodecConfig) {
        (**self).set_video_config(config);
    }

    fn push_video(&self, packet: EncodedVideoPacket) {
        (**self).push_video(packet);
    }

    fn set_audio_config(&self, config: AudioCodecConfig) {
        (**self).set_audio_config(config);
    }

    fn push_audio(&self, packet: EncodedAudioPacket) {
        (**self).push_audio(packet);
    }
}

/// Commands dispatched by the global hotkey, system tray menu, Win32 IPC, or self-test harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppCommand {
    SaveClip,
    OpenClipsFolder,
    OpenKropp,
    ReloadConfig,
    Quit,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_clock_is_monotonic() {
        let clock = MediaClock::new();
        let t0 = clock.now_100ns();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let t1 = clock.now_100ns();
        assert!(t1 >= t0);
        assert!(t1 - t0 >= 40_000); // >= 4ms in 100ns ticks
    }
}
