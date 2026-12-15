use crate::types::{
    AudioCodecConfig, AudioTrackSnapshot, BufferStats, ClipSnapshot, EncodedAudioPacket,
    EncodedVideoPacket, PacketSink, VideoCodecConfig, TICKS_PER_SEC,
};
use anyhow::{anyhow, Result};
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap, VecDeque};

struct BufferInner {
    duration_100ns: i64,
    retention_100ns: i64,
    video_config: Option<VideoCodecConfig>,
    video_packets: VecDeque<EncodedVideoPacket>,
    video_bytes: usize,
    audio_configs: BTreeMap<u8, AudioCodecConfig>,
    audio_tracks: HashMap<u8, VecDeque<EncodedAudioPacket>>,
    audio_bytes: usize,
}

impl BufferInner {
    fn evict_video(&mut self) {
        let Some(latest_pts) = self.video_packets.back().map(|p| p.pts_100ns) else {
            return;
        };

        let target_cutoff = latest_pts.saturating_sub(self.duration_100ns);
        let hard_cutoff = latest_pts.saturating_sub(self.retention_100ns);

        // Always keep the most recent keyframe at or before the target cutoff so
        // `snapshot()` yields at least `duration_secs` starting cleanly on an IDR frame.
        let latest_pre_cutoff_kf = self
            .video_packets
            .iter()
            .enumerate()
            .rev()
            .find(|(_, pkt)| pkt.is_keyframe && pkt.pts_100ns <= target_cutoff)
            .map(|(idx, _)| idx);

        if let Some(keep_idx) = latest_pre_cutoff_kf {
            for _ in 0..keep_idx {
                if let Some(old) = self.video_packets.pop_front() {
                    self.video_bytes = self.video_bytes.saturating_sub(old.data.len());
                }
            }
        } else {
            // No keyframe at or before target_cutoff yet; only trim anything beyond
            // hard retention so we never leak unbounded RAM during warm-up or long GOPs.
            while let Some(front) = self.video_packets.front() {
                if front.pts_100ns < hard_cutoff && self.video_packets.len() > 1 {
                    if let Some(old) = self.video_packets.pop_front() {
                        self.video_bytes = self.video_bytes.saturating_sub(old.data.len());
                    }
                } else {
                    break;
                }
            }
        }

        // Safety cap against a misbehaving encoder that stops emitting keyframes altogether:
        // never retain more than 2x the total retention window.
        let max_age_cutoff = latest_pts.saturating_sub(self.retention_100ns.saturating_mul(2));
        while let Some(front) = self.video_packets.front() {
            if front.pts_100ns < max_age_cutoff && self.video_packets.len() > 1 {
                if let Some(old) = self.video_packets.pop_front() {
                    self.video_bytes = self.video_bytes.saturating_sub(old.data.len());
                }
            } else {
                break;
            }
        }

        // Trim audio tracks to match the retained video horizon (with 1s slack).
        if let Some(oldest_video_pts) = self.video_packets.front().map(|p| p.pts_100ns) {
            let audio_floor = oldest_video_pts.saturating_sub(TICKS_PER_SEC);
            self.evict_all_audio_before(audio_floor);
        }
    }

    fn evict_all_audio_before(&mut self, floor_pts: i64) {
        for queue in self.audio_tracks.values_mut() {
            while let Some(front) = queue.front() {
                if front.pts_100ns.saturating_add(front.duration_100ns) < floor_pts {
                    if let Some(old) = queue.pop_front() {
                        self.audio_bytes = self.audio_bytes.saturating_sub(old.data.len());
                    }
                } else {
                    break;
                }
            }
        }
    }

    fn evict_audio_track(&mut self, track_id: u8, latest_audio_pts: i64) {
        let floor_pts = match self.video_packets.front() {
            Some(v) => v.pts_100ns.saturating_sub(TICKS_PER_SEC),
            None => latest_audio_pts.saturating_sub(self.retention_100ns),
        };

        if let Some(queue) = self.audio_tracks.get_mut(&track_id) {
            while let Some(front) = queue.front() {
                if front.pts_100ns.saturating_add(front.duration_100ns) < floor_pts {
                    if let Some(old) = queue.pop_front() {
                        self.audio_bytes = self.audio_bytes.saturating_sub(old.data.len());
                    }
                } else {
                    break;
                }
            }
        }
    }
}

/// Thread-safe, zero-disk-write RAM ring buffer for encoded H.264 video and multi-track AAC audio.
pub struct ReplayBuffer {
    inner: Mutex<BufferInner>,
}

impl ReplayBuffer {
    /// Create a new `ReplayBuffer` retaining `duration_secs` of clip history plus
    /// `keyframe_margin_secs` of lookback margin so snapshots always begin on an IDR keyframe.
    pub fn new(duration_secs: u32, keyframe_margin_secs: u32) -> Self {
        let dur = (duration_secs.max(1) as i64) * TICKS_PER_SEC;
        let margin = (keyframe_margin_secs as i64) * TICKS_PER_SEC;
        Self {
            inner: Mutex::new(BufferInner {
                duration_100ns: dur,
                retention_100ns: dur.saturating_add(margin),
                video_config: None,
                video_packets: VecDeque::new(),
                video_bytes: 0,
                audio_configs: BTreeMap::new(),
                audio_tracks: HashMap::new(),
                audio_bytes: 0,
            }),
        }
    }

    /// Take an immutable snapshot of the last `duration_secs` (aligned to the nearest preceding
    /// IDR keyframe) with all video and multi-track audio timestamps normalized to start at 0.
    ///
    /// Designed to hold the lock briefly (memcpy of compressed packets in RAM) so live capture
    /// is never blocked while the MP4 muxer writes to disk on a background thread.
    pub fn snapshot(&self) -> Result<ClipSnapshot> {
        let guard = self.inner.lock();

        let video_config = guard
            .video_config
            .clone()
            .ok_or_else(|| anyhow!("replay buffer has no video codec config yet"))?;

        if guard.video_packets.is_empty() {
            return Err(anyhow!("replay buffer contains no video packets yet"));
        }

        let latest_pts = guard
            .video_packets
            .iter()
            .map(|p| p.pts_100ns)
            .max()
            .unwrap_or(0);
        let latest_video_end = guard
            .video_packets
            .back()
            .map(|p| p.pts_100ns.saturating_add(p.duration_100ns.max(0)))
            .unwrap_or(latest_pts);

        let target_cutoff = latest_pts.saturating_sub(guard.duration_100ns);

        // Prefer the most recent IDR keyframe at or before target_cutoff.
        // If the buffer hasn't filled to `duration_secs` yet, fall back to the earliest IDR keyframe.
        let start_idx = guard
            .video_packets
            .iter()
            .enumerate()
            .rev()
            .find(|(_, pkt)| pkt.is_keyframe && pkt.pts_100ns <= target_cutoff)
            .or_else(|| {
                guard
                    .video_packets
                    .iter()
                    .enumerate()
                    .find(|(_, pkt)| pkt.is_keyframe)
            })
            .map(|(idx, _)| idx)
            .ok_or_else(|| anyhow!("replay buffer contains no IDR keyframe yet"))?;

        let start_pkt = &guard.video_packets[start_idx];
        let base_ts = start_pkt.pts_100ns.min(start_pkt.dts_100ns);

        let mut video_packets = Vec::with_capacity(guard.video_packets.len() - start_idx);
        for pkt in guard.video_packets.iter().skip(start_idx) {
            let mut cloned = pkt.clone();
            cloned.pts_100ns = cloned.pts_100ns.saturating_sub(base_ts);
            cloned.dts_100ns = cloned.dts_100ns.saturating_sub(base_ts);
            video_packets.push(cloned);
        }

        let mut audio_tracks = Vec::with_capacity(guard.audio_configs.len());
        for (&track_id, cfg) in &guard.audio_configs {
            let mut packets = Vec::new();
            if let Some(queue) = guard.audio_tracks.get(&track_id) {
                for pkt in queue.iter() {
                    if pkt.pts_100ns >= base_ts && pkt.pts_100ns <= latest_video_end {
                        let mut cloned = pkt.clone();
                        cloned.pts_100ns = cloned.pts_100ns.saturating_sub(base_ts);
                        packets.push(cloned);
                    }
                }
            }
            audio_tracks.push(AudioTrackSnapshot {
                config: cfg.clone(),
                packets,
            });
        }

        Ok(ClipSnapshot {
            video_config,
            video_packets,
            audio_tracks,
        })
    }

    /// Return current live buffer statistics for diagnostics and logging.
    pub fn stats(&self) -> BufferStats {
        let guard = self.inner.lock();
        let buffered_audio_packets = guard.audio_tracks.values().map(VecDeque::len).sum();
        let buffered_duration_secs = match (guard.video_packets.front(), guard.video_packets.back())
        {
            (Some(first), Some(last)) => {
                let span_100ns = last
                    .pts_100ns
                    .saturating_sub(first.pts_100ns)
                    .saturating_add(last.duration_100ns.max(0))
                    .max(0);
                span_100ns as f64 / TICKS_PER_SEC as f64
            }
            _ => 0.0,
        };

        BufferStats {
            buffered_video_packets: guard.video_packets.len(),
            buffered_video_bytes: guard.video_bytes,
            buffered_audio_packets,
            buffered_audio_bytes: guard.audio_bytes,
            buffered_duration_secs,
            has_video_config: guard.video_config.is_some(),
            audio_track_count: guard.audio_configs.len(),
        }
    }

    pub fn buffered_video_bytes(&self) -> usize {
        self.inner.lock().video_bytes
    }

    pub fn buffered_audio_bytes(&self) -> usize {
        self.inner.lock().audio_bytes
    }

    pub fn buffered_duration_secs(&self) -> f64 {
        self.stats().buffered_duration_secs
    }
}

impl PacketSink for ReplayBuffer {
    fn set_video_config(&self, config: VideoCodecConfig) {
        self.inner.lock().video_config = Some(config);
    }

    fn push_video(&self, packet: EncodedVideoPacket) {
        let mut guard = self.inner.lock();
        guard.video_bytes = guard.video_bytes.saturating_add(packet.data.len());
        guard.video_packets.push_back(packet);
        guard.evict_video();
    }

    fn set_audio_config(&self, config: AudioCodecConfig) {
        let mut guard = self.inner.lock();
        guard.audio_tracks.entry(config.track_id).or_default();
        guard.audio_configs.insert(config.track_id, config);
    }

    fn push_audio(&self, packet: EncodedAudioPacket) {
        let mut guard = self.inner.lock();
        let track_id = packet.track_id;
        let pts = packet.pts_100ns;
        guard.audio_bytes = guard.audio_bytes.saturating_add(packet.data.len());
        guard
            .audio_tracks
            .entry(track_id)
            .or_default()
            .push_back(packet);
        guard.evict_audio_track(track_id, pts);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_video_config() -> VideoCodecConfig {
        VideoCodecConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            sps: vec![0x67, 0x64, 0x00, 0x2A],
            pps: vec![0x68, 0xEE, 0x3C, 0x80],
        }
    }

    fn sample_audio_config(track_id: u8, name: &str) -> AudioCodecConfig {
        AudioCodecConfig {
            track_id,
            name: name.to_string(),
            sample_rate: 48_000,
            channels: 2,
            audio_specific_config: vec![0x11, 0x90],
        }
    }

    fn make_video_pkt(frame_idx: i64, fps: i64, gop: i64, payload_len: usize) -> EncodedVideoPacket {
        let dur = TICKS_PER_SEC / fps;
        let pts = frame_idx * dur;
        EncodedVideoPacket {
            pts_100ns: pts,
            dts_100ns: pts,
            duration_100ns: dur,
            is_keyframe: frame_idx % gop == 0,
            data: vec![0xAB; payload_len],
        }
    }

    #[test]
    fn thirty_second_eviction_and_keyframe_alignment() {
        let buf = ReplayBuffer::new(30, 2);
        buf.set_video_config(sample_video_config());

        // Feed 45 seconds of 10fps video with 1-second GOP (keyframe every 10 frames).
        let fps = 10;
        let gop = 10;
        for f in 0..(45 * fps) {
            buf.push_video(make_video_pkt(f, fps, gop, 100));
        }

        let stats = buf.stats();
        assert!(stats.has_video_config);
        // Should keep ~30..31 seconds (not 45 seconds).
        assert!(
            stats.buffered_duration_secs >= 29.9 && stats.buffered_duration_secs <= 31.5,
            "unexpected buffered duration: {:.2}s",
            stats.buffered_duration_secs
        );
        assert_eq!(
            stats.buffered_video_bytes,
            stats.buffered_video_packets * 100
        );

        let snap = buf.snapshot().expect("snapshot should succeed");
        assert!(snap.video_packets[0].is_keyframe, "clip must start on IDR");
        assert_eq!(snap.video_packets[0].pts_100ns, 0, "first PTS must be 0");
        assert_eq!(snap.video_packets[0].dts_100ns, 0, "first DTS must be 0");

        let last_pts = snap.video_packets.last().unwrap().pts_100ns;
        let clip_secs = (last_pts + snap.video_packets.last().unwrap().duration_100ns) as f64
            / TICKS_PER_SEC as f64;
        assert!(
            clip_secs >= 30.0 && clip_secs <= 31.1,
            "clip duration should be ~30-31s, got {:.2}s",
            clip_secs
        );
    }

    #[test]
    fn keyframe_lookback_preserves_pre_cutoff_idr_with_larger_gop() {
        let buf = ReplayBuffer::new(10, 2);
        buf.set_video_config(sample_video_config());

        // 10fps, keyframe every 3 seconds (30 frames). Push 14.5 seconds (145 frames, last frame at 14.4s).
        // Target cutoff = 14.4 - 10.0 = 4.4s -> latest keyframe <= 4.4s is at t = 3.0s (frame 30).
        for f in 0..145 {
            buf.push_video(make_video_pkt(f, 10, 30, 64));
        }

        let snap = buf.snapshot().unwrap();
        assert!(snap.video_packets[0].is_keyframe);
        assert_eq!(snap.video_packets[0].pts_100ns, 0);
        // Frames 30..145 => 115 frames (11.5s)
        assert_eq!(snap.video_packets.len(), 115);
    }

    #[test]
    fn short_recording_starts_from_first_keyframe_even_with_leading_p_frames() {
        let buf = ReplayBuffer::new(30, 2);
        buf.set_video_config(sample_video_config());

        // Push 3 leading P-frames before the first IDR at frame 3, total 20 frames (2s).
        let dur = TICKS_PER_SEC / 10;
        for f in 0..20 {
            buf.push_video(EncodedVideoPacket {
                pts_100ns: f * dur,
                dts_100ns: f * dur,
                duration_100ns: dur,
                is_keyframe: f == 3 || f == 13,
                data: vec![1, 2, 3],
            });
        }

        let snap = buf.snapshot().unwrap();
        assert_eq!(snap.video_packets.len(), 17);
        assert!(snap.video_packets[0].is_keyframe);
        assert_eq!(snap.video_packets[0].pts_100ns, 0);
        assert_eq!(snap.video_packets[1].pts_100ns, dur);
    }

    #[test]
    fn multi_track_audio_alignment_and_normalization() {
        let buf = ReplayBuffer::new(5, 2);
        buf.set_video_config(sample_video_config());
        buf.set_audio_config(sample_audio_config(0, "Desktop Audio"));
        buf.set_audio_config(sample_audio_config(1, "Microphone"));

        // Push 10s of 10fps video (1s GOP) + 2 audio tracks at 100ms intervals.
        for f in 0..100 {
            buf.push_video(make_video_pkt(f, 10, 10, 50));
            let pts = f * (TICKS_PER_SEC / 10);
            buf.push_audio(EncodedAudioPacket {
                track_id: 0,
                pts_100ns: pts,
                duration_100ns: TICKS_PER_SEC / 10,
                data: vec![0x10; 20],
            });
            buf.push_audio(EncodedAudioPacket {
                track_id: 1,
                pts_100ns: pts + 50_000, // +5ms offset
                duration_100ns: TICKS_PER_SEC / 10,
                data: vec![0x20; 16],
            });
        }

        let stats = buf.stats();
        assert_eq!(stats.audio_track_count, 2);
        assert!(stats.buffered_audio_bytes > 0);
        assert!(stats.buffered_audio_packets > 0);

        let snap = buf.snapshot().unwrap();
        assert_eq!(snap.audio_tracks.len(), 2);
        assert_eq!(snap.audio_tracks[0].config.track_id, 0);
        assert_eq!(snap.audio_tracks[0].config.name, "Desktop Audio");
        assert_eq!(snap.audio_tracks[1].config.track_id, 1);
        assert_eq!(snap.audio_tracks[1].config.name, "Microphone");

        // Track 0 starts at 0, track 1 starts at +5ms (50_000 ticks), matching video cut point.
        assert_eq!(snap.audio_tracks[0].packets[0].pts_100ns, 0);
        assert_eq!(snap.audio_tracks[1].packets[0].pts_100ns, 50_000);
        // Same span as video packets
        assert_eq!(
            snap.audio_tracks[0].packets.len(),
            snap.video_packets.len()
        );
    }

    #[test]
    fn snapshot_errors_when_empty_or_missing_config() {
        let buf = ReplayBuffer::new(30, 2);
        assert!(buf.snapshot().is_err());

        buf.set_video_config(sample_video_config());
        assert!(buf.snapshot().is_err());

        // Only a P-frame, no keyframe
        buf.push_video(EncodedVideoPacket {
            pts_100ns: 0,
            dts_100ns: 0,
            duration_100ns: 166_667,
            is_keyframe: false,
            data: vec![0x00, 0x00, 0x00, 0x01, 0x41],
        });
        assert!(buf.snapshot().is_err());
    }
}
