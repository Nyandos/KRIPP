use crate::types::{AudioTrackSnapshot, ClipSnapshot, TICKS_PER_SEC};
use anyhow::{anyhow, Context, Result};
use chrono::Local;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

const MOVIE_TIMESCALE: u32 = 1000;
const VIDEO_TIMESCALE: u32 = 90_000;
const MP4_EPOCH_OFFSET_SECS: u64 = 2_082_844_800; // 1904-01-01 to 1970-01-01

/// Atomically write a `ClipSnapshot` to `<output_dir>/<filename_prefix>_YYYYMMDD_HHMMSS.mp4`.
///
/// Creates `output_dir` if missing, writes to a sibling `.tmp` file first, and atomically
/// renames it into place so partial files are never visible.
pub fn write_mp4(
    snapshot: &ClipSnapshot,
    output_dir: &Path,
    filename_prefix: &str,
) -> Result<PathBuf> {
    fs::create_dir_all(output_dir).with_context(|| {
        format!(
            "failed to create clips output directory {}",
            output_dir.display()
        )
    })?;

    let prefix = if filename_prefix.trim().is_empty() {
        "kripp"
    } else {
        filename_prefix.trim()
    };

    let stamp = Local::now().format("%Y%m%d_%H%M%S");
    let mut final_path = output_dir.join(format!("{prefix}_{stamp}.mp4"));
    let mut suffix = 1u32;
    while final_path.exists() {
        final_path = output_dir.join(format!("{prefix}_{stamp}_{suffix}.mp4"));
        suffix += 1;
    }

    write_mp4_to_path(snapshot, &final_path)?;
    Ok(final_path)
}

/// Atomically write a `ClipSnapshot` to an exact target `.mp4` path via a `.tmp` staging file.
pub fn write_mp4_to_path(snapshot: &ClipSnapshot, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create parent directory {}", parent.display())
            })?;
        }
    }

    let tmp_name = format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("clip.mp4")
    );
    let tmp_path = path.with_file_name(tmp_name);

    let write_res = (|| -> Result<()> {
        let file = File::create(&tmp_path)
            .with_context(|| format!("failed to create staging file {}", tmp_path.display()))?;
        let mut writer = BufWriter::with_capacity(1024 * 1024, file);
        mux_snapshot_to_writer(snapshot, &mut writer)?;
        writer
            .flush()
            .with_context(|| format!("failed to flush staging file {}", tmp_path.display()))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    // Replace existing target if writing to an explicit path.
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to rename staging file {} to {}",
            tmp_path.display(),
            path.display()
        )
    })?;

    Ok(())
}

/// Pure-Rust ISO BMFF / MP4 muxer writing fast-start (`ftyp` -> `moov` -> `mdat`) directly to `W`.
pub fn mux_snapshot_to_writer<W: Write>(snapshot: &ClipSnapshot, writer: &mut W) -> Result<()> {
    if snapshot.video_packets.is_empty() {
        return Err(anyhow!("cannot mux MP4: snapshot has no video packets"));
    }

    let mp4_now = current_mp4_timestamp();

    // 1. Convert Annex-B video packets to 4-byte length-prefixed AVCC samples,
    //    and opportunistically recover SPS/PPS if VideoCodecConfig omitted them.
    let mut sps = strip_annexb_start_code(&snapshot.video_config.sps).to_vec();
    let mut pps = strip_annexb_start_code(&snapshot.video_config.pps).to_vec();

    let mut video_samples: Vec<Vec<u8>> = Vec::with_capacity(snapshot.video_packets.len());
    let mut video_sample_sizes: Vec<u32> = Vec::with_capacity(snapshot.video_packets.len());
    let mut video_sync_samples: Vec<u32> = Vec::new();

    for (idx, pkt) in snapshot.video_packets.iter().enumerate() {
        let avcc = annexb_to_avcc(&pkt.data, &mut sps, &mut pps);
        if avcc.is_empty() {
            return Err(anyhow!("video packet {} converted to empty AVCC sample", idx));
        }
        video_sample_sizes.push(avcc.len() as u32);
        video_samples.push(avcc);
        if pkt.is_keyframe {
            video_sync_samples.push((idx + 1) as u32);
        }
    }

    if sps.is_empty() || pps.is_empty() {
        return Err(anyhow!(
            "cannot mux H.264 MP4: missing SPS ({} bytes) or PPS ({} bytes)",
            sps.len(),
            pps.len()
        ));
    }

    // Compute video STTS (DTS deltas in 90kHz) and optional CTTS (PTS - DTS offsets).
    let fps = snapshot.video_config.fps.max(1);
    let default_video_delta = (VIDEO_TIMESCALE / fps).max(1);
    let mut video_dts_90k: Vec<i64> = Vec::with_capacity(snapshot.video_packets.len());
    let mut video_pts_90k: Vec<i64> = Vec::with_capacity(snapshot.video_packets.len());
    for pkt in &snapshot.video_packets {
        video_dts_90k.push(scale_100ns(pkt.dts_100ns, VIDEO_TIMESCALE));
        video_pts_90k.push(scale_100ns(pkt.pts_100ns, VIDEO_TIMESCALE));
    }

    let mut video_deltas: Vec<u32> = Vec::with_capacity(video_dts_90k.len());
    let mut cursor_dts = video_dts_90k[0];
    for i in 0..video_dts_90k.len() {
        let delta = if i + 1 < video_dts_90k.len() {
            let next_dts = video_dts_90k[i + 1];
            if next_dts > cursor_dts {
                (next_dts - cursor_dts) as u32
            } else {
                default_video_delta
            }
        } else {
            let last_dur = scale_100ns(snapshot.video_packets[i].duration_100ns, VIDEO_TIMESCALE);
            if last_dur > 0 {
                last_dur as u32
            } else {
                default_video_delta
            }
        };
        let delta = delta.max(1);
        cursor_dts += delta as i64;
        video_deltas.push(delta);
    }

    let video_media_duration: u64 = video_deltas.iter().map(|&d| d as u64).sum();
    let video_movie_duration: u64 =
        rescale_u64(video_media_duration, VIDEO_TIMESCALE, MOVIE_TIMESCALE).max(1);

    let mut ctts_offsets: Vec<i32> = Vec::with_capacity(video_dts_90k.len());
    let mut needs_ctts = false;
    let mut ctts_has_negative = false;
    for i in 0..video_dts_90k.len() {
        let off = (video_pts_90k[i] - video_dts_90k[i]) as i32;
        if off != 0 {
            needs_ctts = true;
        }
        if off < 0 {
            ctts_has_negative = true;
        }
        ctts_offsets.push(off);
    }

    // 2. Prepare non-empty audio tracks.
    let prepared_audio: Vec<PreparedAudioTrack> = snapshot
        .audio_tracks
        .iter()
        .filter(|t| !t.packets.is_empty())
        .enumerate()
        .map(|(i, track)| prepare_audio_track(track, (i + 2) as u32))
        .collect();

    // 3. Build ~1-second interleaved chunks across video (track_idx = 0) and audio tracks (1..).
    let mut chunks: Vec<ChunkPlan> = Vec::new();
    let mut video_chunk_sample_counts: Vec<u32> = Vec::new();
    {
        let mut start = 0usize;
        while start < video_samples.len() {
            let start_pts = snapshot.video_packets[start].pts_100ns;
            let mut end = start + 1;
            while end < video_samples.len()
                && snapshot.video_packets[end].pts_100ns - start_pts < TICKS_PER_SEC
            {
                end += 1;
            }
            let byte_len: u64 = video_sample_sizes[start..end]
                .iter()
                .map(|&s| s as u64)
                .sum();
            let chunk_idx_in_track = video_chunk_sample_counts.len();
            video_chunk_sample_counts.push((end - start) as u32);
            chunks.push(ChunkPlan {
                start_pts_100ns: start_pts,
                track_slot: 0,
                chunk_idx_in_track,
                sample_range: start..end,
                byte_len,
                rel_offset: 0,
            });
            start = end;
        }
    }

    let mut audio_chunk_sample_counts: Vec<Vec<u32>> =
        vec![Vec::new(); prepared_audio.len()];
    for (a_idx, atrack) in prepared_audio.iter().enumerate() {
        let mut start = 0usize;
        while start < atrack.packets.len() {
            let start_pts = atrack.packets[start].pts_100ns;
            let mut end = start + 1;
            while end < atrack.packets.len()
                && atrack.packets[end].pts_100ns - start_pts < TICKS_PER_SEC
            {
                end += 1;
            }
            let byte_len: u64 = atrack.sample_sizes[start..end]
                .iter()
                .map(|&s| s as u64)
                .sum();
            let chunk_idx_in_track = audio_chunk_sample_counts[a_idx].len();
            audio_chunk_sample_counts[a_idx].push((end - start) as u32);
            chunks.push(ChunkPlan {
                start_pts_100ns: start_pts,
                track_slot: a_idx + 1,
                chunk_idx_in_track,
                sample_range: start..end,
                byte_len,
                rel_offset: 0,
            });
            start = end;
        }
    }

    // Interleave chronologically while preserving strict in-track chunk ordering.
    chunks.sort_by_key(|c| (c.start_pts_100ns, c.track_slot, c.chunk_idx_in_track));

    let mut video_rel_offsets = vec![0u64; video_chunk_sample_counts.len()];
    let mut audio_rel_offsets: Vec<Vec<u64>> = audio_chunk_sample_counts
        .iter()
        .map(|counts| vec![0u64; counts.len()])
        .collect();

    let mut total_mdat_payload: u64 = 0;
    for c in &mut chunks {
        c.rel_offset = total_mdat_payload;
        if c.track_slot == 0 {
            video_rel_offsets[c.chunk_idx_in_track] = c.rel_offset;
        } else {
            audio_rel_offsets[c.track_slot - 1][c.chunk_idx_in_track] = c.rel_offset;
        }
        total_mdat_payload += c.byte_len;
    }

    let mdat_large = 8u64.saturating_add(total_mdat_payload) > u32::MAX as u64;
    let mdat_header_len: u64 = if mdat_large { 16 } else { 8 };

    // 4. Build `ftyp`.
    let ftyp = build_ftyp();

    // Compute overall movie duration across video and audio tracks.
    let mut movie_duration = video_movie_duration;
    for atrack in &prepared_audio {
        movie_duration = movie_duration.max(atrack.movie_duration_ms + atrack.initial_delay_ms);
    }

    let video_stts = rle_u32(&video_deltas);
    let video_stsc = build_stsc_entries(&video_chunk_sample_counts);
    let video_ctts = if needs_ctts {
        Some((ctts_has_negative, rle_i32(&ctts_offsets)))
    } else {
        None
    };

    let build_moov_with = |base_offset: u64, use_co64: bool| -> Vec<u8> {
        let mut moov = Vec::with_capacity(16 * 1024);
        write_box(&mut moov, b"moov", |b| {
            write_mvhd(
                b,
                mp4_now,
                MOVIE_TIMESCALE,
                movie_duration,
                (2 + prepared_audio.len()) as u32,
            );

            // Video track (track_id = 1)
            write_box(b, b"trak", |trak| {
                write_tkhd(
                    trak,
                    mp4_now,
                    1,
                    video_movie_duration,
                    snapshot.video_config.width,
                    snapshot.video_config.height,
                    0,
                    0,
                );
                write_box(trak, b"mdia", |mdia| {
                    write_mdhd(mdia, mp4_now, VIDEO_TIMESCALE, video_media_duration);
                    write_hdlr(mdia, b"vide", "VideoHandler");
                    write_box(mdia, b"minf", |minf| {
                        write_vmhd(minf);
                        write_dinf(minf);
                        write_box(minf, b"stbl", |stbl| {
                            write_video_stsd(
                                stbl,
                                snapshot.video_config.width as u16,
                                snapshot.video_config.height as u16,
                                &sps,
                                &pps,
                            );
                            write_stts(stbl, &video_stts);
                            if let Some((signed, ref entries)) = video_ctts {
                                write_ctts(stbl, signed, entries);
                            }
                            if !video_sync_samples.is_empty() {
                                write_stss(stbl, &video_sync_samples);
                            }
                            write_stsc(stbl, &video_stsc);
                            write_stsz(stbl, &video_sample_sizes);
                            write_chunk_offsets(stbl, &video_rel_offsets, base_offset, use_co64);
                        });
                    });
                });
            });

            // Audio tracks (track_id = 2, 3, ...)
            for (a_idx, atrack) in prepared_audio.iter().enumerate() {
                let stsc = build_stsc_entries(&audio_chunk_sample_counts[a_idx]);
                write_box(b, b"trak", |trak| {
                    write_tkhd(
                        trak,
                        mp4_now,
                        atrack.mp4_track_id,
                        atrack.movie_duration_ms + atrack.initial_delay_ms,
                        0,
                        0,
                        1,      // alternate_group = 1 for audio tracks
                        0x0100, // volume = 1.0
                    );
                    if atrack.initial_delay_ms > 0 {
                        write_edts_delay(trak, atrack.initial_delay_ms, atrack.movie_duration_ms);
                    }
                    write_box(trak, b"mdia", |mdia| {
                        write_mdhd(mdia, mp4_now, atrack.sample_rate, atrack.media_duration);
                        write_hdlr(mdia, b"soun", &atrack.name);
                        write_box(mdia, b"minf", |minf| {
                            write_smhd(minf);
                            write_dinf(minf);
                            write_box(minf, b"stbl", |stbl| {
                                write_audio_stsd(
                                    stbl,
                                    atrack.mp4_track_id as u16,
                                    atrack.channels,
                                    atrack.sample_rate,
                                    atrack.avg_bitrate,
                                    atrack.max_bitrate,
                                    &atrack.audio_specific_config,
                                );
                                write_stts(stbl, &atrack.stts);
                                write_stsc(stbl, &stsc);
                                write_stsz(stbl, &atrack.sample_sizes);
                                write_chunk_offsets(
                                    stbl,
                                    &audio_rel_offsets[a_idx],
                                    base_offset,
                                    use_co64,
                                );
                            });
                        });
                    });
                });
            }
        });
        moov
    };

    // 5. Two-pass `moov` sizing to compute exact absolute `mdat` chunk offsets (fast-start!).
    let mut use_co64 = total_mdat_payload > (u32::MAX as u64 - 64 * 1024 * 1024);
    let moov_pass1 = build_moov_with(0, use_co64);
    let mut mdat_data_start = ftyp.len() as u64 + moov_pass1.len() as u64 + mdat_header_len;
    if !use_co64 && mdat_data_start.saturating_add(total_mdat_payload) > u32::MAX as u64 {
        use_co64 = true;
        let moov_pass1b = build_moov_with(0, true);
        mdat_data_start = ftyp.len() as u64 + moov_pass1b.len() as u64 + mdat_header_len;
    }

    let moov = build_moov_with(mdat_data_start, use_co64);
    debug_assert_eq!(
        ftyp.len() as u64 + moov.len() as u64 + mdat_header_len,
        mdat_data_start
    );

    // 6. Write `ftyp`, `moov`, and `mdat` sequentially!
    writer.write_all(&ftyp)?;
    writer.write_all(&moov)?;

    if mdat_large {
        writer.write_all(&1u32.to_be_bytes())?;
        writer.write_all(b"mdat")?;
        writer.write_all(&(16u64 + total_mdat_payload).to_be_bytes())?;
    } else {
        writer.write_all(&((8u64 + total_mdat_payload) as u32).to_be_bytes())?;
        writer.write_all(b"mdat")?;
    }

    for c in &chunks {
        if c.track_slot == 0 {
            for sample in &video_samples[c.sample_range.clone()] {
                writer.write_all(sample)?;
            }
        } else {
            let atrack = &prepared_audio[c.track_slot - 1];
            for pkt in &atrack.packets[c.sample_range.clone()] {
                writer.write_all(&pkt.data)?;
            }
        }
    }

    Ok(())
}

struct ChunkPlan {
    start_pts_100ns: i64,
    track_slot: usize,
    chunk_idx_in_track: usize,
    sample_range: std::ops::Range<usize>,
    byte_len: u64,
    rel_offset: u64,
}

struct PreparedAudioTrack<'a> {
    mp4_track_id: u32,
    name: String,
    sample_rate: u32,
    channels: u16,
    audio_specific_config: Vec<u8>,
    packets: &'a [crate::types::EncodedAudioPacket],
    sample_sizes: Vec<u32>,
    stts: Vec<(u32, u32)>,
    media_duration: u64,
    movie_duration_ms: u64,
    initial_delay_ms: u64,
    avg_bitrate: u32,
    max_bitrate: u32,
}

fn prepare_audio_track<'a>(
    track: &'a AudioTrackSnapshot,
    mp4_track_id: u32,
) -> PreparedAudioTrack<'a> {
    let sample_rate = track.config.sample_rate.max(8_000);
    let channels = track.config.channels.max(1);
    let asc = if track.config.audio_specific_config.is_empty() {
        synthesize_aac_lc_asc(sample_rate, channels)
    } else {
        track.config.audio_specific_config.clone()
    };

    let sample_sizes: Vec<u32> = track.packets.iter().map(|p| p.data.len() as u32).collect();
    let total_bytes: u64 = sample_sizes.iter().map(|&s| s as u64).sum();

    // If audio begins slightly after video frame 0, record initial delay for `edts`/`elst`.
    let first_pts = track.packets[0].pts_100ns.max(0);
    let initial_delay_ms = if first_pts >= 10_000 {
        scale_100ns(first_pts, MOVIE_TIMESCALE) as u64
    } else {
        0
    };

    // Compute sample durations in `sample_rate` units (1024 samples per AAC-LC frame at 48kHz)
    // using cumulative PTS tracking to eliminate long-term A/V drift.
    let pts_sr: Vec<i64> = track
        .packets
        .iter()
        .map(|p| scale_100ns(p.pts_100ns, sample_rate))
        .collect();

    let mut deltas: Vec<u32> = Vec::with_capacity(track.packets.len());
    let mut cursor = pts_sr[0];
    for i in 0..track.packets.len() {
        let nominal = {
            let scaled = scale_100ns(track.packets[i].duration_100ns, sample_rate);
            if scaled > 0 {
                scaled as u32
            } else {
                1024
            }
        };
        let delta = if i + 1 < track.packets.len() {
            let next = pts_sr[i + 1];
            if next > cursor {
                (next - cursor) as u32
            } else {
                nominal
            }
        } else {
            nominal
        };
        let delta = delta.max(1);
        cursor += delta as i64;
        deltas.push(delta);
    }

    let media_duration: u64 = deltas.iter().map(|&d| d as u64).sum();
    let movie_duration_ms = rescale_u64(media_duration, sample_rate, MOVIE_TIMESCALE).max(1);

    let duration_secs = media_duration as f64 / sample_rate as f64;
    let avg_bitrate = if duration_secs > 0.01 {
        ((total_bytes as f64 * 8.0) / duration_secs).round() as u32
    } else {
        192_000
    };
    let max_frame_bytes = sample_sizes.iter().copied().max().unwrap_or(512) as u64;
    let max_bitrate = ((max_frame_bytes * 8 * sample_rate as u64) / 1024)
        .max(avg_bitrate as u64) as u32;

    let name = if track.config.name.is_empty() {
        format!("Audio Track {}", track.config.track_id)
    } else {
        track.config.name.clone()
    };

    PreparedAudioTrack {
        mp4_track_id,
        name,
        sample_rate,
        channels,
        audio_specific_config: asc,
        packets: &track.packets,
        sample_sizes,
        stts: rle_u32(&deltas),
        media_duration,
        movie_duration_ms,
        initial_delay_ms,
        avg_bitrate: avg_bitrate.max(32_000),
        max_bitrate: max_bitrate.max(64_000),
    }
}

/// Fallback 2-byte MPEG-4 AudioSpecificConfig for AAC-LC (audioObjectType = 2).
fn synthesize_aac_lc_asc(sample_rate: u32, channels: u16) -> Vec<u8> {
    let freq_idx: u16 = match sample_rate {
        96_000 => 0,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        12_000 => 9,
        11_025 => 10,
        8_000 => 11,
        _ => 3, // default 48kHz
    };
    let ch = channels.min(7);
    let bits: u16 = (2u16 << 11) | (freq_idx << 7) | (ch << 3);
    bits.to_be_bytes().to_vec()
}

/// Strip an optional leading Annex-B start code (`00 00 00 01` or `00 00 01`) from a raw NALU.
fn strip_annexb_start_code(data: &[u8]) -> &[u8] {
    if data.starts_with(&[0, 0, 0, 1]) {
        &data[4..]
    } else if data.starts_with(&[0, 0, 1]) {
        &data[3..]
    } else {
        data
    }
}

/// Split an Annex-B byte stream into individual raw NAL unit slices (without start codes).
pub fn split_annexb_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut nalus = Vec::new();
    let len = data.len();
    let mut i = 0;

    // Locate start code positions as `(sc_start, nalu_start)`.
    let mut starts: Vec<(usize, usize)> = Vec::new();
    while i + 2 < len {
        if data[i] == 0 && data[i + 1] == 0 {
            if i + 3 < len && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            } else if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            }
        }
        i += 1;
    }

    if starts.is_empty() {
        if !data.is_empty() {
            nalus.push(data);
        }
        return nalus;
    }

    for idx in 0..starts.len() {
        let nalu_start = starts[idx].1;
        let nalu_end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            len
        };
        if nalu_start < nalu_end {
            nalus.push(&data[nalu_start..nalu_end]);
        }
    }

    nalus
}

/// Convert an H.264 Annex-B access unit to 4-byte length-prefixed AVCC format for `mdat`.
/// Strips SPS (type 7), PPS (type 8), and AUD (type 9) NALUs when VCL slices are present,
/// and populates `fallback_sps` / `fallback_pps` if they were empty.
fn annexb_to_avcc(data: &[u8], fallback_sps: &mut Vec<u8>, fallback_pps: &mut Vec<u8>) -> Vec<u8> {
    let nalus = split_annexb_nalus(data);
    let mut kept: Vec<&[u8]> = Vec::with_capacity(nalus.len());

    for nalu in &nalus {
        if nalu.is_empty() {
            continue;
        }
        let nal_type = nalu[0] & 0x1F;
        match nal_type {
            7 => {
                if fallback_sps.is_empty() {
                    *fallback_sps = nalu.to_vec();
                }
            }
            8 => {
                if fallback_pps.is_empty() {
                    *fallback_pps = nalu.to_vec();
                }
            }
            9 => {
                // Access Unit Delimiter — not needed in AVCC MP4 samples
            }
            _ => kept.push(nalu),
        }
    }

    // If a packet only contained non-VCL NALUs, keep them so the sample isn't empty.
    let source = if kept.is_empty() { &nalus } else { &kept };

    let total_len: usize = source.iter().map(|n| 4 + n.len()).sum();
    let mut out = Vec::with_capacity(total_len);
    for nalu in source {
        out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
        out.extend_from_slice(nalu);
    }
    out
}

#[inline]
fn scale_100ns(ticks_100ns: i64, timescale: u32) -> i64 {
    let num = (ticks_100ns as i128) * (timescale as i128);
    if num >= 0 {
        ((num + (TICKS_PER_SEC as i128 / 2)) / TICKS_PER_SEC as i128) as i64
    } else {
        ((num - (TICKS_PER_SEC as i128 / 2)) / TICKS_PER_SEC as i128) as i64
    }
}

#[inline]
fn rescale_u64(val: u64, from_scale: u32, to_scale: u32) -> u64 {
    (((val as u128) * (to_scale as u128) + (from_scale as u128 / 2)) / from_scale as u128) as u64
}

fn current_mp4_timestamp() -> u32 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    unix.saturating_add(MP4_EPOCH_OFFSET_SECS)
        .min(u32::MAX as u64) as u32
}

fn rle_u32(values: &[u32]) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    for &v in values {
        if let Some(last) = out.last_mut() {
            if last.1 == v {
                last.0 += 1;
                continue;
            }
        }
        out.push((1, v));
    }
    out
}

fn rle_i32(values: &[i32]) -> Vec<(u32, i32)> {
    let mut out: Vec<(u32, i32)> = Vec::new();
    for &v in values {
        if let Some(last) = out.last_mut() {
            if last.1 == v {
                last.0 += 1;
                continue;
            }
        }
        out.push((1, v));
    }
    out
}

/// Build compressed `stsc` entries: `(first_chunk_1based, samples_per_chunk, sample_desc_idx = 1)`.
fn build_stsc_entries(chunk_sample_counts: &[u32]) -> Vec<(u32, u32, u32)> {
    let mut entries: Vec<(u32, u32, u32)> = Vec::new();
    let mut prev_count: Option<u32> = None;
    for (idx, &count) in chunk_sample_counts.iter().enumerate() {
        if prev_count != Some(count) {
            entries.push(((idx + 1) as u32, count, 1));
            prev_count = Some(count);
        }
    }
    entries
}

// ============================================================================
// ISO BMFF Box Writers
// ============================================================================

fn write_box(out: &mut Vec<u8>, box_type: &[u8; 4], body: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(box_type);
    body(out);
    let size = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

fn write_full_box(
    out: &mut Vec<u8>,
    box_type: &[u8; 4],
    version: u8,
    flags: u32,
    body: impl FnOnce(&mut Vec<u8>),
) {
    write_box(out, box_type, |b| {
        let vf = ((version as u32) << 24) | (flags & 0x00FF_FFFF);
        b.extend_from_slice(&vf.to_be_bytes());
        body(b);
    });
}

fn build_ftyp() -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    write_box(&mut out, b"ftyp", |b| {
        b.extend_from_slice(b"isom");
        b.extend_from_slice(&0x0000_0200u32.to_be_bytes());
        b.extend_from_slice(b"isom");
        b.extend_from_slice(b"iso2");
        b.extend_from_slice(b"avc1");
        b.extend_from_slice(b"mp41");
    });
    out
}

fn write_unity_matrix(b: &mut Vec<u8>) {
    let matrix: [u32; 9] = [
        0x0001_0000, 0, 0,
        0, 0x0001_0000, 0,
        0, 0, 0x4000_0000,
    ];
    for v in matrix {
        b.extend_from_slice(&v.to_be_bytes());
    }
}

fn write_mvhd(
    out: &mut Vec<u8>,
    now: u32,
    timescale: u32,
    duration: u64,
    next_track_id: u32,
) {
    let dur32 = duration.min(u32::MAX as u64) as u32;
    write_full_box(out, b"mvhd", 0, 0, |b| {
        b.extend_from_slice(&now.to_be_bytes()); // creation_time
        b.extend_from_slice(&now.to_be_bytes()); // modification_time
        b.extend_from_slice(&timescale.to_be_bytes());
        b.extend_from_slice(&dur32.to_be_bytes());
        b.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate = 1.0
        b.extend_from_slice(&0x0100u16.to_be_bytes()); // volume = 1.0
        b.extend_from_slice(&[0u8; 10]); // reserved
        write_unity_matrix(b);
        b.extend_from_slice(&[0u8; 24]); // pre_defined
        b.extend_from_slice(&next_track_id.to_be_bytes());
    });
}

#[allow(clippy::too_many_arguments)]
fn write_tkhd(
    out: &mut Vec<u8>,
    now: u32,
    track_id: u32,
    duration: u64,
    width: u32,
    height: u32,
    alternate_group: u16,
    volume: u16,
) {
    let dur32 = duration.min(u32::MAX as u64) as u32;
    // flags = 0x03 (track_enabled | track_in_movie)
    write_full_box(out, b"tkhd", 0, 0x0000_0003, |b| {
        b.extend_from_slice(&now.to_be_bytes());
        b.extend_from_slice(&now.to_be_bytes());
        b.extend_from_slice(&track_id.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes()); // reserved
        b.extend_from_slice(&dur32.to_be_bytes());
        b.extend_from_slice(&[0u8; 8]); // reserved
        b.extend_from_slice(&0u16.to_be_bytes()); // layer
        b.extend_from_slice(&alternate_group.to_be_bytes());
        b.extend_from_slice(&volume.to_be_bytes());
        b.extend_from_slice(&0u16.to_be_bytes()); // reserved
        write_unity_matrix(b);
        b.extend_from_slice(&(width << 16).to_be_bytes()); // 16.16 fixed-point
        b.extend_from_slice(&(height << 16).to_be_bytes()); // 16.16 fixed-point
    });
}

fn write_edts_delay(out: &mut Vec<u8>, delay_ms: u64, media_dur_ms: u64) {
    write_box(out, b"edts", |edts| {
        write_full_box(edts, b"elst", 0, 0, |b| {
            b.extend_from_slice(&2u32.to_be_bytes()); // entry_count = 2
            // Entry 1: empty edit for initial delay
            b.extend_from_slice(&(delay_ms.min(u32::MAX as u64) as u32).to_be_bytes());
            b.extend_from_slice(&(-1i32).to_be_bytes()); // media_time = -1 (empty)
            b.extend_from_slice(&1u16.to_be_bytes()); // media_rate_integer
            b.extend_from_slice(&0u16.to_be_bytes()); // media_rate_fraction
            // Entry 2: play media from time 0
            b.extend_from_slice(&(media_dur_ms.min(u32::MAX as u64) as u32).to_be_bytes());
            b.extend_from_slice(&0i32.to_be_bytes()); // media_time = 0
            b.extend_from_slice(&1u16.to_be_bytes());
            b.extend_from_slice(&0u16.to_be_bytes());
        });
    });
}

fn write_mdhd(out: &mut Vec<u8>, now: u32, timescale: u32, duration: u64) {
    let dur32 = duration.min(u32::MAX as u64) as u32;
    write_full_box(out, b"mdhd", 0, 0, |b| {
        b.extend_from_slice(&now.to_be_bytes());
        b.extend_from_slice(&now.to_be_bytes());
        b.extend_from_slice(&timescale.to_be_bytes());
        b.extend_from_slice(&dur32.to_be_bytes());
        b.extend_from_slice(&0x55C4u16.to_be_bytes()); // language = "und"
        b.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    });
}

fn write_hdlr(out: &mut Vec<u8>, handler_type: &[u8; 4], name: &str) {
    write_full_box(out, b"hdlr", 0, 0, |b| {
        b.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
        b.extend_from_slice(handler_type);
        b.extend_from_slice(&[0u8; 12]); // reserved
        b.extend_from_slice(name.as_bytes());
        b.push(0); // null-terminated UTF-8 string
    });
}

fn write_vmhd(out: &mut Vec<u8>) {
    write_full_box(out, b"vmhd", 0, 0x0000_0001, |b| {
        b.extend_from_slice(&0u16.to_be_bytes()); // graphicsmode
        b.extend_from_slice(&[0u8; 6]); // opcolor[3]
    });
}

fn write_smhd(out: &mut Vec<u8>) {
    write_full_box(out, b"smhd", 0, 0, |b| {
        b.extend_from_slice(&0u16.to_be_bytes()); // balance
        b.extend_from_slice(&0u16.to_be_bytes()); // reserved
    });
}

fn write_dinf(out: &mut Vec<u8>) {
    write_box(out, b"dinf", |dinf| {
        write_full_box(dinf, b"dref", 0, 0, |dref| {
            dref.extend_from_slice(&1u32.to_be_bytes()); // entry_count = 1
            write_full_box(dref, b"url ", 0, 0x0000_0001, |_| {
                // flags = 1 means self-contained media data in this file
            });
        });
    });
}

fn write_video_stsd(out: &mut Vec<u8>, width: u16, height: u16, sps: &[u8], pps: &[u8]) {
    write_full_box(out, b"stsd", 0, 0, |stsd| {
        stsd.extend_from_slice(&1u32.to_be_bytes()); // entry_count = 1
        write_box(stsd, b"avc1", |avc1| {
            avc1.extend_from_slice(&[0u8; 6]); // reserved
            avc1.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
            avc1.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
            avc1.extend_from_slice(&width.to_be_bytes());
            avc1.extend_from_slice(&height.to_be_bytes());
            avc1.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution 72 dpi
            avc1.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution 72 dpi
            avc1.extend_from_slice(&0u32.to_be_bytes()); // reserved
            avc1.extend_from_slice(&1u16.to_be_bytes()); // frame_count
            avc1.extend_from_slice(&[0u8; 32]); // compressorname
            avc1.extend_from_slice(&0x0018u16.to_be_bytes()); // depth = 24
            avc1.extend_from_slice(&0xFFFFu16.to_be_bytes()); // pre_defined = -1

            // AVCDecoderConfigurationRecord (`avcC`)
            write_box(avc1, b"avcC", |avcc| {
                let profile_idc = sps.get(1).copied().unwrap_or(0x64);
                let profile_compat = sps.get(2).copied().unwrap_or(0x00);
                let level_idc = sps.get(3).copied().unwrap_or(0x2A);

                avcc.push(1); // configurationVersion
                avcc.push(profile_idc);
                avcc.push(profile_compat);
                avcc.push(level_idc);
                avcc.push(0xFF); // 6 reserved '1' bits + lengthSizeMinusOne = 3 (4-byte lengths)
                avcc.push(0xE1); // 3 reserved '1' bits + numOfSequenceParameterSets = 1
                avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
                avcc.extend_from_slice(sps);
                avcc.push(1); // numOfPictureParameterSets = 1
                avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
                avcc.extend_from_slice(pps);

                // ISO 14496-15 High Profile extension fields (4:2:0, 8-bit luma/chroma)
                if matches!(profile_idc, 100 | 110 | 122 | 144) {
                    avcc.push(0xFC | 0x01); // chroma_format = 1 (4:2:0)
                    avcc.push(0xF8); // bit_depth_luma_minus8 = 0
                    avcc.push(0xF8); // bit_depth_chroma_minus8 = 0
                    avcc.push(0x00); // numOfSequenceParameterSetExt = 0
                }
            });
        });
    });
}

fn write_audio_stsd(
    out: &mut Vec<u8>,
    es_id: u16,
    channels: u16,
    sample_rate: u32,
    avg_bitrate: u32,
    max_bitrate: u32,
    audio_specific_config: &[u8],
) {
    write_full_box(out, b"stsd", 0, 0, |stsd| {
        stsd.extend_from_slice(&1u32.to_be_bytes()); // entry_count = 1
        write_box(stsd, b"mp4a", |mp4a| {
            mp4a.extend_from_slice(&[0u8; 6]); // reserved
            mp4a.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
            mp4a.extend_from_slice(&[0u8; 8]); // reserved[2]
            mp4a.extend_from_slice(&channels.to_be_bytes());
            mp4a.extend_from_slice(&16u16.to_be_bytes()); // samplesize = 16
            mp4a.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
            mp4a.extend_from_slice(&0u16.to_be_bytes()); // reserved
            mp4a.extend_from_slice(&(sample_rate << 16).to_be_bytes()); // 16.16 fixed-point

            write_esds(mp4a, es_id, avg_bitrate, max_bitrate, audio_specific_config);
        });
    });
}

fn write_descriptor_length(out: &mut Vec<u8>, len: usize) {
    // ISO 14496-1 expandable base-128 descriptor size
    if len < 0x80 {
        out.push(len as u8);
    } else if len < 0x4000 {
        out.push(((len >> 7) as u8) | 0x80);
        out.push((len & 0x7F) as u8);
    } else {
        out.push(((len >> 21) as u8 & 0x7F) | 0x80);
        out.push(((len >> 14) as u8 & 0x7F) | 0x80);
        out.push(((len >> 7) as u8 & 0x7F) | 0x80);
        out.push((len & 0x7F) as u8);
    }
}

fn write_esds(
    out: &mut Vec<u8>,
    es_id: u16,
    avg_bitrate: u32,
    max_bitrate: u32,
    asc: &[u8],
) {
    // DecoderSpecificInfo (tag 0x05)
    let mut dec_spec = Vec::with_capacity(2 + asc.len());
    dec_spec.push(0x05);
    write_descriptor_length(&mut dec_spec, asc.len());
    dec_spec.extend_from_slice(asc);

    // DecoderConfigDescriptor (tag 0x04)
    let mut dec_cfg_payload = Vec::with_capacity(13 + dec_spec.len());
    dec_cfg_payload.push(0x40); // objectTypeIndication = MPEG-4 Audio
    dec_cfg_payload.push(0x15); // streamType = AudioStream (5 << 2) | 1
    dec_cfg_payload.extend_from_slice(&[0x00, 0x18, 0x00]); // bufferSizeDB = 6144
    dec_cfg_payload.extend_from_slice(&max_bitrate.to_be_bytes());
    dec_cfg_payload.extend_from_slice(&avg_bitrate.to_be_bytes());
    dec_cfg_payload.extend_from_slice(&dec_spec);

    let mut dec_cfg = Vec::with_capacity(2 + dec_cfg_payload.len());
    dec_cfg.push(0x04);
    write_descriptor_length(&mut dec_cfg, dec_cfg_payload.len());
    dec_cfg.extend_from_slice(&dec_cfg_payload);

    // SLConfigDescriptor (tag 0x06)
    let sl_cfg = [0x06u8, 0x01, 0x02];

    // ES_Descriptor (tag 0x03)
    let mut es_payload = Vec::with_capacity(3 + dec_cfg.len() + sl_cfg.len());
    es_payload.extend_from_slice(&es_id.to_be_bytes());
    es_payload.push(0x00); // flags
    es_payload.extend_from_slice(&dec_cfg);
    es_payload.extend_from_slice(&sl_cfg);

    write_full_box(out, b"esds", 0, 0, |b| {
        b.push(0x03);
        write_descriptor_length(b, es_payload.len());
        b.extend_from_slice(&es_payload);
    });
}

fn write_stts(out: &mut Vec<u8>, entries: &[(u32, u32)]) {
    write_full_box(out, b"stts", 0, 0, |b| {
        b.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for &(count, delta) in entries {
            b.extend_from_slice(&count.to_be_bytes());
            b.extend_from_slice(&delta.to_be_bytes());
        }
    });
}

fn write_ctts(out: &mut Vec<u8>, signed: bool, entries: &[(u32, i32)]) {
    let version = if signed { 1 } else { 0 };
    write_full_box(out, b"ctts", version, 0, |b| {
        b.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for &(count, offset) in entries {
            b.extend_from_slice(&count.to_be_bytes());
            b.extend_from_slice(&offset.to_be_bytes());
        }
    });
}

fn write_stss(out: &mut Vec<u8>, sync_samples: &[u32]) {
    write_full_box(out, b"stss", 0, 0, |b| {
        b.extend_from_slice(&(sync_samples.len() as u32).to_be_bytes());
        for &sample_num in sync_samples {
            b.extend_from_slice(&sample_num.to_be_bytes());
        }
    });
}

fn write_stsc(out: &mut Vec<u8>, entries: &[(u32, u32, u32)]) {
    write_full_box(out, b"stsc", 0, 0, |b| {
        b.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for &(first_chunk, samples_per_chunk, desc_idx) in entries {
            b.extend_from_slice(&first_chunk.to_be_bytes());
            b.extend_from_slice(&samples_per_chunk.to_be_bytes());
            b.extend_from_slice(&desc_idx.to_be_bytes());
        }
    });
}

fn write_stsz(out: &mut Vec<u8>, sample_sizes: &[u32]) {
    write_full_box(out, b"stsz", 0, 0, |b| {
        b.extend_from_slice(&0u32.to_be_bytes()); // sample_size = 0 (variable)
        b.extend_from_slice(&(sample_sizes.len() as u32).to_be_bytes());
        for &sz in sample_sizes {
            b.extend_from_slice(&sz.to_be_bytes());
        }
    });
}

fn write_chunk_offsets(out: &mut Vec<u8>, rel_offsets: &[u64], base_offset: u64, use_co64: bool) {
    if use_co64 {
        write_full_box(out, b"co64", 0, 0, |b| {
            b.extend_from_slice(&(rel_offsets.len() as u32).to_be_bytes());
            for &rel in rel_offsets {
                b.extend_from_slice(&(base_offset + rel).to_be_bytes());
            }
        });
    } else {
        write_full_box(out, b"stco", 0, 0, |b| {
            b.extend_from_slice(&(rel_offsets.len() as u32).to_be_bytes());
            for &rel in rel_offsets {
                b.extend_from_slice(&((base_offset + rel) as u32).to_be_bytes());
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AudioCodecConfig, EncodedAudioPacket, EncodedVideoPacket, VideoCodecConfig};

    /// Parse all ISO BMFF boxes in a slice (recursively for known containers) and validate sizes.
    /// Records `(fourcc, absolute_file_offset, box_size)`.
    fn collect_boxes(data: &[u8], base_offset: usize, out: &mut Vec<(String, usize, usize)>) {
        let mut pos = 0usize;
        while pos < data.len() {
            assert!(
                pos + 8 <= data.len(),
                "truncated box header at offset {}",
                base_offset + pos
            );
            let size = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
            let name = String::from_utf8_lossy(&data[pos + 4..pos + 8]).to_string();
            assert!(size >= 8, "invalid box size {} for {}", size, name);
            assert!(
                pos + size <= data.len(),
                "box {} at {} overflows slice (size {}, len {})",
                name,
                base_offset + pos,
                size,
                data.len()
            );
            let abs_pos = base_offset + pos;
            out.push((name.clone(), abs_pos, size));

            let body = &data[pos + 8..pos + size];
            match name.as_str() {
                "moov" | "trak" | "mdia" | "minf" | "stbl" | "dinf" | "edts" => {
                    collect_boxes(body, abs_pos + 8, out);
                }
                "stsd" => {
                    // FullBox header (4) + entry_count (4)
                    collect_boxes(&body[8..], abs_pos + 16, out);
                }
                "avc1" => {
                    // VisualSampleEntry fixed body is 78 bytes before child `avcC`
                    collect_boxes(&body[78..], abs_pos + 8 + 78, out);
                }
                "mp4a" => {
                    // AudioSampleEntry fixed body is 28 bytes before child `esds`
                    collect_boxes(&body[28..], abs_pos + 8 + 28, out);
                }
                _ => {}
            }

            pos += size;
        }
        assert_eq!(pos, data.len(), "box sizes must sum exactly to container length");
    }

    fn make_synthetic_snapshot(num_audio_tracks: u8) -> ClipSnapshot {
        // Synthetic High-profile 1080p SPS & PPS (raw without Annex-B start codes)
        let sps = vec![0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9, 0x40, 0x78, 0x02, 0x27, 0xE5];
        let pps = vec![0x68, 0xEE, 0x3C, 0x80];

        let mut video_packets = Vec::new();
        let frame_dur = TICKS_PER_SEC / 60; // 166_666 ticks
        for i in 0..120i64 {
            let is_kf = i % 60 == 0;
            let mut data = Vec::new();
            if is_kf {
                // Include SPS + PPS + IDR in Annex-B to test stripping & conversion
                data.extend_from_slice(&[0, 0, 0, 1]);
                data.extend_from_slice(&sps);
                data.extend_from_slice(&[0, 0, 0, 1]);
                data.extend_from_slice(&pps);
                data.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, 0xFF]);
            } else {
                // 3-byte start code non-IDR P-frame
                data.extend_from_slice(&[0, 0, 1, 0x41, 0x9A, 0x01, 0x02]);
            }
            video_packets.push(EncodedVideoPacket {
                pts_100ns: i * frame_dur,
                dts_100ns: i * frame_dur,
                duration_100ns: frame_dur,
                is_keyframe: is_kf,
                data,
            });
        }

        let mut audio_tracks = Vec::new();
        let aac_dur = (1024 * TICKS_PER_SEC) / 48_000; // 213_333 ticks (~21.33ms)
        for tid in 0..num_audio_tracks {
            let mut packets = Vec::new();
            for j in 0..94i64 {
                packets.push(EncodedAudioPacket {
                    track_id: tid,
                    pts_100ns: j * aac_dur,
                    duration_100ns: aac_dur,
                    data: vec![0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C, tid],
                });
            }
            audio_tracks.push(AudioTrackSnapshot {
                config: AudioCodecConfig {
                    track_id: tid,
                    name: if tid == 0 {
                        "Desktop Audio".into()
                    } else {
                        format!("Mic {}", tid)
                    },
                    sample_rate: 48_000,
                    channels: 2,
                    audio_specific_config: vec![0x11, 0x90],
                },
                packets,
            });
        }

        ClipSnapshot {
            video_config: VideoCodecConfig {
                width: 1920,
                height: 1080,
                fps: 60,
                sps,
                pps,
            },
            video_packets,
            audio_tracks,
        }
    }

    #[test]
    fn annexb_splitter_handles_3_and_4_byte_start_codes() {
        let stream = [
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, // 4-byte SPS
            0, 0, 1, 0x68, 0xEE, // 3-byte PPS
            0, 0, 0, 1, 0x65, 0xAA, 0xBB, // 4-byte IDR
        ];
        let nalus = split_annexb_nalus(&stream);
        assert_eq!(nalus.len(), 3);
        assert_eq!(nalus[0], &[0x67, 0x64, 0x00, 0x2A]);
        assert_eq!(nalus[1], &[0x68, 0xEE]);
        assert_eq!(nalus[2], &[0x65, 0xAA, 0xBB]);
    }

    #[test]
    fn muxes_valid_mp4_with_video_and_multi_track_audio() {
        let snap = make_synthetic_snapshot(2);
        let mut mp4_bytes = Vec::new();
        mux_snapshot_to_writer(&snap, &mut mp4_bytes).expect("muxing should succeed");

        let mut boxes = Vec::new();
        collect_boxes(&mp4_bytes, 0, &mut boxes);

        // Top-level fast-start layout: ftyp -> moov -> mdat
        let top_level: Vec<&str> = boxes
            .iter()
            .filter(|(n, _, _)| matches!(n.as_str(), "ftyp" | "moov" | "mdat"))
            .map(|(n, _, _)| n.as_str())
            .collect();
        assert_eq!(top_level, vec!["ftyp", "moov", "mdat"]);

        let count_of = |tag: &str| boxes.iter().filter(|(n, _, _)| n == tag).count();
        assert_eq!(count_of("mvhd"), 1);
        assert_eq!(count_of("trak"), 3); // 1 video + 2 audio tracks
        assert_eq!(count_of("avc1"), 1);
        assert_eq!(count_of("avcC"), 1);
        assert_eq!(count_of("stss"), 1);
        assert_eq!(count_of("mp4a"), 2);
        assert_eq!(count_of("esds"), 2);
        assert_eq!(count_of("stts"), 3);
        assert_eq!(count_of("stsc"), 3);
        assert_eq!(count_of("stsz"), 3);
        assert_eq!(count_of("stco"), 3);

        // Verify `mdat` contains length-prefixed AVCC IDR frame (len=5, 0x65...)
        let (_, mdat_pos, mdat_size) = boxes.iter().find(|(n, _, _)| n == "mdat").unwrap();
        let mdat_payload = &mp4_bytes[*mdat_pos + 8..*mdat_pos + *mdat_size];
        assert_eq!(&mdat_payload[0..4], &5u32.to_be_bytes());
        assert_eq!(mdat_payload[4] & 0x1F, 5); // IDR slice

        // Verify EVERY `stco` chunk offset across all 3 tracks points inside `mdat`!
        let mdat_start = (*mdat_pos + 8) as u32;
        let mdat_end = (*mdat_pos + *mdat_size) as u32;
        let stco_boxes: Vec<(usize, usize)> = boxes
            .iter()
            .filter(|(n, _, _)| n == "stco")
            .map(|(_, p, s)| (*p, *s))
            .collect();
        assert_eq!(stco_boxes.len(), 3);

        for (track_idx, (stco_pos, _)) in stco_boxes.iter().enumerate() {
            let entry_count =
                u32::from_be_bytes(mp4_bytes[stco_pos + 12..stco_pos + 16].try_into().unwrap())
                    as usize;
            assert!(entry_count >= 1);
            for i in 0..entry_count {
                let off_pos = stco_pos + 16 + i * 4;
                let chunk_off =
                    u32::from_be_bytes(mp4_bytes[off_pos..off_pos + 4].try_into().unwrap());
                assert!(
                    chunk_off >= mdat_start && chunk_off < mdat_end,
                    "track {} chunk {} offset {} outside mdat [{}..{})",
                    track_idx,
                    i,
                    chunk_off,
                    mdat_start,
                    mdat_end
                );
                // First video chunk starts right at `mdat_start` with our 5-byte AVCC IDR
                if track_idx == 0 && i == 0 {
                    assert_eq!(chunk_off, mdat_start);
                    let p = chunk_off as usize;
                    assert_eq!(&mp4_bytes[p..p + 4], &5u32.to_be_bytes());
                    assert_eq!(mp4_bytes[p + 4], 0x65);
                }
            }
        }

        // Verify `esds` contains the exact 2-byte AudioSpecificConfig `[0x11, 0x90]`
        for (_, esds_pos, esds_size) in boxes.iter().filter(|(n, _, _)| n == "esds") {
            let esds_bytes = &mp4_bytes[*esds_pos..*esds_pos + *esds_size];
            assert!(
                esds_bytes.windows(4).any(|w| w == [0x05, 0x02, 0x11, 0x90]),
                "esds must embed DecSpecificInfo tag 0x05 with [0x11, 0x90]"
            );
        }
    }

    #[test]
    fn muxes_video_only_and_delayed_audio_with_elst() {
        // Video-only
        let snap_vo = make_synthetic_snapshot(0);
        let mut out_vo = Vec::new();
        mux_snapshot_to_writer(&snap_vo, &mut out_vo).unwrap();
        let mut boxes_vo = Vec::new();
        collect_boxes(&out_vo, 0, &mut boxes_vo);
        assert_eq!(boxes_vo.iter().filter(|(n, _, _)| n == "trak").count(), 1);
        assert_eq!(boxes_vo.iter().filter(|(n, _, _)| n == "mp4a").count(), 0);

        // Delayed audio (+100ms) emits edts/elst
        let mut snap_delayed = make_synthetic_snapshot(1);
        for pkt in &mut snap_delayed.audio_tracks[0].packets {
            pkt.pts_100ns += 1_000_000; // +100ms
        }
        let mut out_del = Vec::new();
        mux_snapshot_to_writer(&snap_delayed, &mut out_del).unwrap();
        let mut boxes_del = Vec::new();
        collect_boxes(&out_del, 0, &mut boxes_del);
        assert_eq!(boxes_del.iter().filter(|(n, _, _)| n == "edts").count(), 1);
        assert_eq!(boxes_del.iter().filter(|(n, _, _)| n == "elst").count(), 1);
    }

    #[test]
    fn atomic_write_mp4_creates_file_without_leaving_tmp() {
        let snap = make_synthetic_snapshot(1);
        let temp_dir = std::env::temp_dir().join(format!(
            "kripp_muxer_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_dir);

        let saved = write_mp4(&snap, &temp_dir, "kripp").expect("write_mp4 should succeed");
        assert!(saved.exists());
        assert!(saved
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("kripp_"));
        assert_eq!(saved.extension().and_then(|e| e.to_str()), Some("mp4"));

        let data = fs::read(&saved).unwrap();
        let mut boxes = Vec::new();
        collect_boxes(&data, 0, &mut boxes);
        assert!(boxes.iter().any(|(n, _, _)| n == "avcC"));
        assert!(boxes.iter().any(|(n, _, _)| n == "esds"));

        // Ensure no leftover .tmp files exist
        let entries: Vec<_> = fs::read_dir(&temp_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries.len(), 1);

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
