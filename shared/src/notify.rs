use std::f32::consts::PI;
use std::sync::Mutex;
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
    let Ok(mut guard) = ACTIVE_SOUND.lock() else {
        return;
    };
    unsafe {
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

/// Synthesize a crisp, pleasant ascending two-tone save chime (~185ms, C6 -> G6) as a PCM WAV.
pub fn generate_save_chime_wav(volume: f32) -> Vec<u8> {
    let vol = volume.clamp(0.0, 1.0);
    let total_ms = 185usize;
    let total_samples = (SAMPLE_RATE as usize * total_ms) / 1000;
    let mut mix = vec![0.0f32; total_samples];

    add_tone(&mut mix, 0, 85, 1046.50, vol * 0.85);
    add_tone(&mut mix, 72, 113, 1567.98, vol);

    encode_mono_pcm16_wav(&mix, SAMPLE_RATE)
}

/// Synthesize a soft descending two-tone error chime (~220ms, E4 -> C4) as a PCM WAV.
pub fn generate_error_tone_wav(volume: f32) -> Vec<u8> {
    let vol = volume.clamp(0.0, 1.0);
    let total_ms = 220usize;
    let total_samples = (SAMPLE_RATE as usize * total_ms) / 1000;
    let mut mix = vec![0.0f32; total_samples];

    add_tone(&mut mix, 0, 105, 329.63, vol * 0.9);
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
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_chunk_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");

    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&num_channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());

    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_size.to_le_bytes());

    for &s in samples {
        let clamped = s.clamp(-1.0, 1.0);
        let pcm = (clamped * i16::MAX as f32).round() as i16;
        out.extend_from_slice(&pcm.to_le_bytes());
    }

    out
}
