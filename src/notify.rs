use parking_lot::Mutex;
use std::f32::consts::PI;
use windows::core::PCWSTR;
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT, SND_PURGE};

const SAMPLE_RATE: u32 = 44_100;

/// Keeps the currently playing in-memory WAV buffer alive until replaced or purged,
/// preventing use-after-free with Win32 `PlaySoundW(SND_MEMORY | SND_ASYNC)`.
static ACTIVE_SOUND: Mutex<Option<Vec<u8>>> = Mutex::new(None);

/// Play a clean, pleasant ascending two-tone chime asynchronously from memory.
pub fn play_save_chime(volume: f32) {
    let vol = volume.clamp(0.0, 1.0);
    if vol <= 0.0001 {
        return;
    }
    let wav = generate_save_chime_wav(vol);
    play_wav_async(wav);
}

/// Play a soft descending two-tone error notification asynchronously from memory.
pub fn play_error_tone(volume: f32) {
    let vol = volume.clamp(0.0, 1.0);
    if vol <= 0.0001 {
        return;
    }
    let wav = generate_error_tone_wav(vol);
    play_wav_async(wav);
}

fn play_wav_async(wav: Vec<u8>) {
    let mut guard = ACTIVE_SOUND.lock();
    unsafe {
        // Stop any previous async playback before dropping the previous buffer.
        let _ = PlaySoundW(PCWSTR::null(), None, SND_PURGE);
    }
    *guard = Some(wav);
    if let Some(ref buf) = *guard {
        let ptr = buf.as_ptr() as *const u16;
        unsafe {
            let _ = PlaySoundW(
                PCWSTR::from_raw(ptr),
                None,
                SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
            );
        }
    }
}

/// Synthesize a crisp, pleasant ascending two-tone save chime (~180ms, C6 -> G6) as a PCM WAV.
pub fn generate_save_chime_wav(volume: f32) -> Vec<u8> {
    let vol = volume.clamp(0.0, 1.0);
    let total_ms = 185usize;
    let total_samples = (SAMPLE_RATE as usize * total_ms) / 1000;
    let mut mix = vec![0.0f32; total_samples];

    // Note 1: C6 (1046.50 Hz), 0..85ms
    add_tone(&mut mix, 0, 85, 1046.50, vol * 0.85);
    // Note 2: G6 (1567.98 Hz), 72..185ms (gentle 13ms overlap for smooth chime feel)
    add_tone(&mut mix, 72, 113, 1567.98, vol);

    encode_mono_pcm16_wav(&mix, SAMPLE_RATE)
}

/// Synthesize a soft descending two-tone error chime (~220ms, E4 -> C4) as a PCM WAV.
pub fn generate_error_tone_wav(volume: f32) -> Vec<u8> {
    let vol = volume.clamp(0.0, 1.0);
    let total_ms = 220usize;
    let total_samples = (SAMPLE_RATE as usize * total_ms) / 1000;
    let mut mix = vec![0.0f32; total_samples];

    // Note 1: E4 (329.63 Hz), 0..105ms
    add_tone(&mut mix, 0, 105, 329.63, vol * 0.9);
    // Note 2: C4 (261.63 Hz), 95..220ms
    add_tone(&mut mix, 95, 125, 261.63, vol * 0.9);

    encode_mono_pcm16_wav(&mix, SAMPLE_RATE)
}

fn add_tone(buf: &mut [f32], start_ms: usize, duration_ms: usize, freq_hz: f32, amp: f32) {
    let start_idx = (SAMPLE_RATE as usize * start_ms) / 1000;
    let len = (SAMPLE_RATE as usize * duration_ms) / 1000;
    if len == 0 || start_idx >= buf.len() {
        return;
    }

    let attack_samples = ((SAMPLE_RATE as usize * 8) / 1000).min(len / 3).max(1);
    let release_samples = ((SAMPLE_RATE as usize * 35) / 1000).min(len / 2).max(1);

    for i in 0..len {
        let idx = start_idx + i;
        if idx >= buf.len() {
            break;
        }
        let t = i as f32 / SAMPLE_RATE as f32;

        // Smooth raised-cosine attack and release with subtle exponential decay.
        let env_attack = if i < attack_samples {
            0.5 * (1.0 - (PI * i as f32 / attack_samples as f32).cos())
        } else {
            1.0
        };
        let env_release = if i >= len - release_samples {
            let r = (len - 1 - i) as f32 / release_samples as f32;
            0.5 * (1.0 - (PI * r).cos())
        } else {
            1.0
        };
        let decay = (-t * 7.0).exp();
        let env = env_attack * env_release * (0.35 + 0.65 * decay);

        // Fundamental sine + gentle second harmonic for bell-like clarity.
        let sample = (2.0 * PI * freq_hz * t).sin() + 0.14 * (4.0 * PI * freq_hz * t).sin();
        buf[idx] += sample * amp * env * 0.85;
    }
}

fn encode_mono_pcm16_wav(samples: &[f32], sample_rate: u32) -> Vec<u8> {
    let num_channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let block_align: u16 = num_channels * (bits_per_sample / 8);
    let byte_rate: u32 = sample_rate * block_align as u32;
    let data_size: u32 = (samples.len() * 2) as u32;
    let riff_chunk_size: u32 = 36 + data_size;

    let mut out = Vec::with_capacity(44 + data_size as usize);
    // RIFF header
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_chunk_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");

    // fmt subchunk
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // AudioFormat = 1 (PCM)
    out.extend_from_slice(&num_channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());

    // data subchunk
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_size.to_le_bytes());

    for &s in samples {
        let clamped = s.clamp(-1.0, 1.0);
        let pcm = (clamped * i16::MAX as f32).round() as i16;
        out.extend_from_slice(&pcm.to_le_bytes());
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_valid_wav(wav: &[u8]) {
        assert!(wav.len() > 44, "WAV must be larger than 44-byte header");
        assert_eq!(&wav[0..4], b"RIFF");
        let riff_size = u32::from_le_bytes(wav[4..8].try_into().unwrap());
        assert_eq!(riff_size as usize, wav.len() - 8);
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        let fmt_size = u32::from_le_bytes(wav[16..20].try_into().unwrap());
        assert_eq!(fmt_size, 16);
        let audio_fmt = u16::from_le_bytes(wav[20..22].try_into().unwrap());
        assert_eq!(audio_fmt, 1); // PCM
        let channels = u16::from_le_bytes(wav[22..24].try_into().unwrap());
        assert_eq!(channels, 1);
        let rate = u32::from_le_bytes(wav[24..28].try_into().unwrap());
        assert_eq!(rate, SAMPLE_RATE);
        let bits = u16::from_le_bytes(wav[34..36].try_into().unwrap());
        assert_eq!(bits, 16);
        assert_eq!(&wav[36..40], b"data");
        let data_size = u32::from_le_bytes(wav[40..44].try_into().unwrap());
        assert_eq!(data_size as usize, wav.len() - 44);
        assert_eq!(data_size % 2, 0);

        // Verify audio is non-silent and begins/ends smoothly near zero.
        let pcm_samples: Vec<i16> = wav[44..]
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        let peak = pcm_samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(peak > 1000, "synthesized chime should be audible, peak={}", peak);
        assert_eq!(pcm_samples[0], 0, "should fade in smoothly from 0");
        assert!(
            pcm_samples.last().unwrap().unsigned_abs() < 50,
            "should fade out cleanly near 0"
        );
    }

    #[test]
    fn save_chime_wav_header_and_duration() {
        let wav = generate_save_chime_wav(0.5);
        assert_valid_wav(&wav);
        let num_samples = (wav.len() - 44) / 2;
        let duration_ms = (num_samples as f64 / SAMPLE_RATE as f64) * 1000.0;
        assert!(
            (170.0..=200.0).contains(&duration_ms),
            "expected ~185ms chime, got {:.1}ms",
            duration_ms
        );
    }

    #[test]
    fn error_tone_wav_header_and_duration() {
        let wav = generate_error_tone_wav(0.5);
        assert_valid_wav(&wav);
        let num_samples = (wav.len() - 44) / 2;
        let duration_ms = (num_samples as f64 / SAMPLE_RATE as f64) * 1000.0;
        assert!(
            (200.0..=240.0).contains(&duration_ms),
            "expected ~220ms error tone, got {:.1}ms",
            duration_ms
        );
    }
}
