use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Top-level KRIPP configuration loaded from `kripp.toml`.
///
/// Every section uses `#[serde(default)]` so partial config files cleanly inherit
/// sensible defaults (1920x1080 @ 60fps, 30s buffer, 18 Mbps H.264, D:\Clips, Alt+T, chime on).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub video: VideoConfig,
    pub audio: AudioConfig,
    pub buffer: BufferConfig,
    pub output: OutputConfig,
    pub hotkey: HotkeyConfig,
    pub notify: NotifyConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            video: VideoConfig::default(),
            audio: AudioConfig::default(),
            buffer: BufferConfig::default(),
            output: OutputConfig::default(),
            hotkey: HotkeyConfig::default(),
            notify: NotifyConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoConfig {
    /// Output encoded video width in pixels (default: 1920).
    pub width: u32,
    /// Output encoded video height in pixels (default: 1080).
    pub height: u32,
    /// Target constant frame rate (default: 60).
    pub fps: u32,
    /// Target H.264 bitrate in bits per second (default: 18_000_000 = 18 Mbps).
    pub bitrate_bps: u32,
    /// Keyframe (IDR) interval in seconds (default: 1 -> GOP size = fps).
    pub gop_secs: u32,
    /// DXGI output / monitor index to capture (default: 0 = primary monitor).
    pub monitor_index: u32,
    /// Prefer hardware H.264 MFT (NVENC on NVIDIA GPUs). Falls back to software only if unavailable.
    pub prefer_hardware: bool,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_bps: 18_000_000,
            gop_secs: 1,
            monitor_index: 0,
            prefer_hardware: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AudioSourceKind {
    /// Default system output loopback (WASAPI AUDCLNT_STREAMFLAGS_LOOPBACK).
    DesktopLoopback,
    /// Future: microphone input capture.
    Microphone,
    /// Future: per-process WASAPI loopback capture.
    ProcessLoopback,
}

impl Default for AudioSourceKind {
    fn default() -> Self {
        Self::DesktopLoopback
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioTrackConfig {
    pub track_id: u8,
    pub name: String,
    pub source: AudioSourceKind,
    pub enabled: bool,
    /// Optional target device or process name for future mic / per-app capture.
    pub target: Option<String>,
}

impl Default for AudioTrackConfig {
    fn default() -> Self {
        Self {
            track_id: 0,
            name: "Desktop Audio".to_string(),
            source: AudioSourceKind::DesktopLoopback,
            enabled: true,
            target: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// Master enable switch for audio capture.
    pub enabled: bool,
    /// Encoded AAC sample rate in Hz (default: 48000).
    pub sample_rate: u32,
    /// Encoded AAC channel count (default: 2 = stereo).
    pub channels: u16,
    /// Encoded AAC bitrate in bits per second (default: 192_000).
    pub bitrate_bps: u32,
    /// Include microphone input mixed into the desktop audio track (default: false).
    pub mic_enabled: bool,
    /// Optional WASAPI capture endpoint ID (`None` = system default communications/console mic).
    pub mic_device_id: Option<String>,
    /// Microphone mix gain in range `0.0..=2.0` (default: 1.0).
    pub mic_volume: f32,
    /// Configured audio tracks (MVP ships with 1 track: Desktop Audio).
    pub tracks: Vec<AudioTrackConfig>,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            sample_rate: 48_000,
            channels: 2,
            bitrate_bps: 192_000,
            mic_enabled: false,
            mic_device_id: None,
            mic_volume: 1.0,
            tracks: vec![AudioTrackConfig::default()],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BufferConfig {
    /// Replay buffer duration in seconds (default: 30).
    pub duration_secs: u32,
    /// Extra lookback margin in seconds to guarantee an IDR keyframe before the cutoff (default: 2).
    pub keyframe_margin_secs: u32,
}

impl Default for BufferConfig {
    fn default() -> Self {
        Self {
            duration_secs: 30,
            keyframe_margin_secs: 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputConfig {
    /// Directory where saved MP4 clips are written (default: `D:\Clips`).
    pub dir: PathBuf,
    /// Prefix for generated clip filenames (`<prefix>_YYYYMMDD_HHMMSS.mp4`).
    pub filename_prefix: String,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            dir: PathBuf::from(r"D:\Clips"),
            filename_prefix: "kripp".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyConfig {
    /// Modifier keys: "Alt", "Ctrl" (or "Control"), "Shift", "Win".
    pub modifiers: Vec<String>,
    /// Primary key name (e.g. "T", "F9", "F10", "S").
    pub key: String,
    /// Optional secondary key for simultaneous chord combos (e.g. "L" for "Alt+T+L").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_key: Option<String>,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            modifiers: vec!["Alt".to_string()],
            key: "T".to_string(),
            secondary_key: None,
        }
    }
}

impl HotkeyConfig {
    /// Normalized optional secondary key (None if empty/whitespace).
    pub fn normalized_secondary_key(&self) -> Option<String> {
        self.secondary_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_uppercase())
    }

    /// Human-readable representation such as `"Alt+T"` or `"Alt+T+L"`.
    pub fn display_string(&self) -> String {
        let mut parts: Vec<String> = self.modifiers.clone();
        parts.push(self.key.clone());
        if let Some(k2) = self.normalized_secondary_key() {
            parts.push(k2);
        }
        parts.join("+")
    }

    /// Validate modifier names and key names against the exact set supported by KRIPP's
    /// Win32 `RegisterHotKey` parser.
    pub fn validate(&self) -> Result<()> {
        for raw in &self.modifiers {
            let m = raw.trim().to_ascii_lowercase();
            match m.as_str() {
                "alt" | "ctrl" | "control" | "shift" | "win" | "windows" | "super" | "meta" | "" => {}
                other => return Err(anyhow!("unsupported hotkey modifier: '{}'", other)),
            }
        }
        validate_key_name(&self.key)?;
        if let Some(k2) = self.normalized_secondary_key() {
            validate_key_name(&k2)?;
            anyhow::ensure!(
                k2 != self.key.trim().to_ascii_uppercase(),
                "secondary key must differ from primary key"
            );
        }
        Ok(())
    }
}

/// Pure-Rust validation for hotkey key names (shared between KRIPP and KROPP).
pub fn validate_key_name(key: &str) -> Result<()> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("hotkey key cannot be empty"));
    }

    let upper = trimmed.to_ascii_uppercase();
    if upper.len() == 1 {
        let ch = upper.as_bytes()[0];
        if ch.is_ascii_uppercase()
            || ch.is_ascii_digit()
            || matches!(
                ch as char,
                '-' | '=' | '+' | '[' | ']' | ';' | '\'' | ',' | '.' | '/' | '\\' | '`'
            )
        {
            return Ok(());
        }
        return Err(anyhow!("unsupported hotkey character: '{}'", trimmed));
    }

    if let Some(rest) = upper.strip_prefix('F') {
        if let Ok(num) = rest.parse::<u32>() {
            if (1..=24).contains(&num) {
                return Ok(());
            }
        }
    }

    if let Some(rest) = upper.strip_prefix("NUMPAD") {
        if let Ok(num) = rest.parse::<u32>() {
            if num <= 9 {
                return Ok(());
            }
        }
    }

    if let Some(hex) = upper.strip_prefix("0X") {
        if let Ok(vk) = u32::from_str_radix(hex, 16) {
            if (1..=0xFE).contains(&vk) {
                return Ok(());
            }
        }
    }

    match upper.as_str() {
        "SPACE" | "INSERT" | "INS" | "DELETE" | "DEL" | "HOME" | "END" | "PAGEUP" | "PGUP"
        | "PAGEDOWN" | "PGDN" | "PAUSE" | "PRINTSCREEN" | "PRTSC" | "SNAPSHOT" | "SCROLLLOCK"
        | "MINUS" | "PLUS" | "EQUALS" => Ok(()),
        _ => Err(anyhow!("unsupported hotkey key name: '{}'", trimmed)),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotifyConfig {
    /// Play a synthesized in-memory chime sound when a clip is saved (default: true).
    pub chime: bool,
    /// Chime volume in range `0.0..=1.0` (default: 0.25).
    pub chime_volume: f32,
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            chime: true,
            chime_volume: 0.25,
        }
    }
}

impl Config {
    /// Parse a `Config` from a TOML string and validate it.
    pub fn parse_toml(s: &str) -> Result<Self> {
        let mut cfg: Config = toml::from_str(s).context("failed to parse kripp.toml")?;
        // Cap FPS at 60 and enforce fixed desktop audio defaults
        if cfg.video.fps > 60 {
            cfg.video.fps = 60;
        }
        cfg.audio.enabled = true;
        cfg.audio.bitrate_bps = 192_000;
        cfg.audio.sample_rate = 48_000;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Serialize this `Config` as pretty-printed TOML.
    pub fn to_toml_pretty(&self) -> Result<String> {
        toml::to_string_pretty(self).context("failed to serialize config to TOML")
    }

    /// Atomically save this `Config` to `path` via a sibling `.tmp` file + rename so
    /// concurrent readers (KRIPP / KROPP) never observe a half-written `kripp.toml`.
    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let text = self.to_toml_pretty()?;

        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create config directory {}", parent.display())
                })?;
            }
        }

        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("kripp.toml");
        let tmp_path = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));

        let write_res = (|| -> Result<()> {
            let mut file = File::create(&tmp_path).with_context(|| {
                format!("failed to create temp config file {}", tmp_path.display())
            })?;
            file.write_all(text.as_bytes()).with_context(|| {
                format!("failed to write temp config file {}", tmp_path.display())
            })?;
            file.sync_all().ok();
            Ok(())
        })();

        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        if let Err(rename_err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(rename_err).with_context(|| {
                format!(
                    "failed to atomically replace config file {}",
                    path.display()
                )
            });
        }

        Ok(())
    }

    /// Load `Config` from `path`, creating a default `kripp.toml` atomically if missing.
    pub fn load_or_create_default(path: &Path) -> Result<Self> {
        Self::load_from_path(path, true)
    }

    /// Load `Config` from `path`. If the file does not exist and `create_if_missing` is true,
    /// atomically writes the default configuration to `path` and returns it.
    pub fn load_from_path(path: &Path, create_if_missing: bool) -> Result<Self> {
        if path.exists() {
            let text = fs::read_to_string(path)
                .with_context(|| format!("failed to read config file {}", path.display()))?;
            Self::parse_toml(&text)
        } else {
            let cfg = Self::default();
            if create_if_missing {
                let _ = cfg.save_atomic(path);
            }
            Ok(cfg)
        }
    }

    /// Basic sanity validation on numeric and string config values.
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            self.video.width >= 16 && self.video.width <= 7680 && self.video.width % 2 == 0,
            "video.width must be even and between 16 and 7680"
        );
        anyhow::ensure!(
            self.video.height >= 16 && self.video.height <= 4320 && self.video.height % 2 == 0,
            "video.height must be even and between 16 and 4320"
        );
        anyhow::ensure!(
            self.video.fps >= 1 && self.video.fps <= 60,
            "video.fps must be between 1 and 60"
        );
        anyhow::ensure!(
            self.video.bitrate_bps >= 100_000,
            "video.bitrate_bps must be >= 100_000"
        );
        anyhow::ensure!(self.video.gop_secs >= 1, "video.gop_secs must be >= 1");
        anyhow::ensure!(
            self.audio.sample_rate == 44_100 || self.audio.sample_rate == 48_000,
            "audio.sample_rate must be 44100 or 48000"
        );
        anyhow::ensure!(
            self.audio.channels == 1 || self.audio.channels == 2,
            "audio.channels must be 1 or 2"
        );
        anyhow::ensure!(
            self.audio.bitrate_bps >= 64_000 && self.audio.bitrate_bps <= 512_000,
            "audio.bitrate_bps must be between 64_000 and 512_000"
        );
        anyhow::ensure!(
            self.audio.mic_volume.is_finite()
                && (0.0..=2.0).contains(&self.audio.mic_volume),
            "audio.mic_volume must be between 0.0 and 2.0"
        );
        anyhow::ensure!(
            self.buffer.duration_secs >= 15 && self.buffer.duration_secs <= 300,
            "buffer.duration_secs must be between 15 and 300"
        );
        anyhow::ensure!(
            !self.output.dir.as_os_str().is_empty(),
            "output.dir must not be empty"
        );
        anyhow::ensure!(
            self.notify.chime_volume.is_finite()
                && (0.0..=1.0).contains(&self.notify.chime_volume),
            "notify.chime_volume must be between 0.0 and 1.0"
        );
        self.hotkey.validate()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_matches_mvp_specs() {
        let cfg = Config::default();
        assert_eq!(cfg.video.width, 1920);
        assert_eq!(cfg.video.height, 1080);
        assert_eq!(cfg.video.fps, 60);
        assert_eq!(cfg.video.bitrate_bps, 18_000_000);
        assert_eq!(cfg.buffer.duration_secs, 30);
        assert_eq!(cfg.output.dir, PathBuf::from(r"D:\Clips"));
        assert_eq!(cfg.hotkey.display_string(), "Alt+T");
        assert!(cfg.notify.chime);
        assert_eq!(cfg.audio.tracks.len(), 1);
        assert_eq!(cfg.audio.tracks[0].track_id, 0);
        assert_eq!(cfg.audio.tracks[0].source, AudioSourceKind::DesktopLoopback);
        cfg.validate().unwrap();
    }

    #[test]
    fn partial_toml_inherits_defaults() {
        let toml_str = r#"
[video]
fps = 30
bitrate_bps = 12000000

[output]
dir = "C:\\Temp\\Clips"
"#;
        let cfg = Config::parse_toml(toml_str).unwrap();
        assert_eq!(cfg.video.width, 1920);
        assert_eq!(cfg.video.height, 1080);
        assert_eq!(cfg.video.fps, 30);
        assert_eq!(cfg.video.bitrate_bps, 12_000_000);
        assert_eq!(cfg.buffer.duration_secs, 30);
        assert_eq!(cfg.output.dir, PathBuf::from(r"C:\Temp\Clips"));
        assert_eq!(cfg.hotkey.display_string(), "Alt+T");
    }

    #[test]
    fn round_trip_toml_serialization() {
        let cfg = Config::default();
        let serialized = cfg.to_toml_pretty().unwrap();
        let reparsed = Config::parse_toml(&serialized).unwrap();
        assert_eq!(reparsed, cfg);
    }

    #[test]
    fn save_atomic_creates_and_replaces_without_leftover_tmp() {
        let dir = std::env::temp_dir().join(format!("kripp_cfg_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("kripp.toml");

        let mut cfg = Config::default();
        cfg.buffer.duration_secs = 45;
        cfg.save_atomic(&path).unwrap();

        let loaded = Config::load_or_create_default(&path).unwrap();
        assert_eq!(loaded.buffer.duration_secs, 45);

        // Overwrite atomically
        cfg.buffer.duration_secs = 15;
        cfg.video.bitrate_bps = 12_000_000;
        cfg.save_atomic(&path).unwrap();

        let reloaded = Config::load_or_create_default(&path).unwrap();
        assert_eq!(reloaded.buffer.duration_secs, 15);
        assert_eq!(reloaded.video.bitrate_bps, 12_000_000);

        // Verify no leftover .tmp files
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].file_name(), "kripp.toml");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hotkey_validation_accepts_valid_and_rejects_invalid() {
        assert!(HotkeyConfig::default().validate().is_ok());
        assert!(HotkeyConfig {
            modifiers: vec!["Ctrl".into(), "Shift".into()],
            key: "F10".into(),
            secondary_key: Some("L".into()),
        }
        .validate()
        .is_ok());

        assert!(HotkeyConfig {
            modifiers: vec!["Hyper".into()],
            key: "T".into(),
            secondary_key: None,
        }
        .validate()
        .is_err());

        assert!(HotkeyConfig {
            modifiers: vec!["Alt".into()],
            key: "NotAKey".into(),
            secondary_key: None,
        }
        .validate()
        .is_err());
    }
}
