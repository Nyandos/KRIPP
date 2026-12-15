use kripp_shared::config::{validate_key_name, Config, HotkeyConfig};
use std::path::PathBuf;

pub const RESOLUTION_PRESETS: &[(u32, u32, &str)] = &[
    (1280, 720, "720p"),
    (1920, 1080, "1080p"),
    (2560, 1440, "1440p"),
];

pub const FPS_PRESETS: &[u32] = &[30, 60, 120];
pub const DURATION_PRESETS: &[u32] = &[15, 30, 60];
pub const AUDIO_BITRATE_PRESETS_KBPS: &[u32] = &[128, 192, 256];
pub const AUDIO_SAMPLE_RATES: &[u32] = &[48_000, 44_100];

/// Editable form state mirroring `kripp_shared::config::Config`.
///
/// Untouched advanced fields (e.g. `prefer_hardware`, `audio.tracks`, `keyframe_margin_secs`)
/// are preserved from `base` so editing in KROPP never clobbers manual `kripp.toml` entries.
#[derive(Debug, Clone)]
pub struct ConfigForm {
    base: Config,

    // Video
    pub width: String,
    pub height: String,
    pub fps: String,
    pub bitrate_mbps: String,
    pub gop_secs: String,
    pub monitor_index: String,

    // Buffer & Output
    pub duration_secs: String,
    pub output_dir: String,
    pub filename_prefix: String,

    // Hotkey
    pub mod_alt: bool,
    pub mod_ctrl: bool,
    pub mod_shift: bool,
    pub mod_win: bool,
    pub hotkey_key: String,

    // Audio & Notify
    pub audio_enabled: bool,
    pub audio_bitrate_kbps: u32,
    pub audio_sample_rate: u32,
    pub mic_enabled: bool,
    pub mic_device_id: Option<String>,
    pub mic_volume: f32,
    pub chime_enabled: bool,
    pub chime_volume: f32,
}

impl ConfigForm {
    pub fn from_config(cfg: &Config) -> Self {
        let mut form = Self {
            base: cfg.clone(),
            width: String::new(),
            height: String::new(),
            fps: String::new(),
            bitrate_mbps: String::new(),
            gop_secs: String::new(),
            monitor_index: String::new(),
            duration_secs: String::new(),
            output_dir: String::new(),
            filename_prefix: String::new(),
            mod_alt: false,
            mod_ctrl: false,
            mod_shift: false,
            mod_win: false,
            hotkey_key: String::new(),
            audio_enabled: true,
            audio_bitrate_kbps: 192,
            audio_sample_rate: 48_000,
            mic_enabled: false,
            mic_device_id: None,
            mic_volume: 1.0,
            chime_enabled: true,
            chime_volume: 0.25,
        };
        form.populate_fields_from(cfg);
        form
    }

    fn populate_fields_from(&mut self, cfg: &Config) {
        self.width = cfg.video.width.to_string();
        self.height = cfg.video.height.to_string();
        self.fps = cfg.video.fps.to_string();
        self.bitrate_mbps = format_mbps(cfg.video.bitrate_bps);
        self.gop_secs = cfg.video.gop_secs.to_string();
        self.monitor_index = cfg.video.monitor_index.to_string();

        self.duration_secs = cfg.buffer.duration_secs.to_string();
        self.output_dir = cfg.output.dir.to_string_lossy().into_owned();
        self.filename_prefix = cfg.output.filename_prefix.clone();

        self.mod_alt = false;
        self.mod_ctrl = false;
        self.mod_shift = false;
        self.mod_win = false;
        for m in &cfg.hotkey.modifiers {
            match m.trim().to_ascii_lowercase().as_str() {
                "alt" => self.mod_alt = true,
                "ctrl" | "control" => self.mod_ctrl = true,
                "shift" => self.mod_shift = true,
                "win" | "windows" | "super" | "meta" => self.mod_win = true,
                _ => {}
            }
        }
        self.hotkey_key = cfg.hotkey.key.clone();

        self.audio_enabled = cfg.audio.enabled;
        self.audio_bitrate_kbps = (cfg.audio.bitrate_bps / 1_000).clamp(64, 512);
        self.audio_sample_rate = if cfg.audio.sample_rate == 44_100 {
            44_100
        } else {
            48_000
        };
        self.mic_enabled = cfg.audio.mic_enabled;
        self.mic_device_id = cfg
            .audio
            .mic_device_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        self.mic_volume = cfg.audio.mic_volume.clamp(0.0, 2.0);
        self.chime_enabled = cfg.notify.chime;
        self.chime_volume = cfg.notify.chime_volume.clamp(0.0, 1.0);
    }

    /// Load default parameter values into the form without modifying `base`
    /// (so `is_dirty()` accurately shows unsaved changes until Apply is clicked).
    pub fn reset_to_defaults(&mut self) {
        let defaults = Config::default();
        self.populate_fields_from(&defaults);
    }

    /// Update the baseline after successfully saving `saved` to disk.
    pub fn mark_saved(&mut self, saved: &Config) {
        self.base = saved.clone();
        self.populate_fields_from(saved);
    }

    pub fn set_resolution(&mut self, w: u32, h: u32) {
        self.width = w.to_string();
        self.height = h.to_string();
    }

    pub fn current_resolution(&self) -> Option<(u32, u32)> {
        let w = self.width.trim().parse::<u32>().ok()?;
        let h = self.height.trim().parse::<u32>().ok()?;
        Some((w, h))
    }

    pub fn set_fps(&mut self, fps: u32) {
        self.fps = fps.to_string();
    }

    pub fn current_fps(&self) -> Option<u32> {
        self.fps.trim().parse::<u32>().ok()
    }

    pub fn set_duration(&mut self, secs: u32) {
        self.duration_secs = secs.to_string();
    }

    pub fn current_duration(&self) -> Option<u32> {
        self.duration_secs.trim().parse::<u32>().ok()
    }

    pub fn build_hotkey(&self) -> HotkeyConfig {
        let mut modifiers = Vec::with_capacity(4);
        if self.mod_ctrl {
            modifiers.push("Ctrl".to_string());
        }
        if self.mod_alt {
            modifiers.push("Alt".to_string());
        }
        if self.mod_shift {
            modifiers.push("Shift".to_string());
        }
        if self.mod_win {
            modifiers.push("Win".to_string());
        }
        HotkeyConfig {
            modifiers,
            key: self.hotkey_key.trim().to_ascii_uppercase(),
        }
    }

    /// Live preview string for the hotkey editor (e.g. `"Alt+T"`), or validation error.
    pub fn hotkey_preview(&self) -> Result<String, String> {
        let hk = self.build_hotkey();
        validate_key_name(&hk.key).map_err(|e| e.to_string())?;
        Ok(hk.display_string())
    }

    /// Parse and validate all form fields into a complete `Config`.
    pub fn to_config(&self) -> Result<Config, String> {
        let width = parse_u32_field(&self.width, "Video width")?;
        let height = parse_u32_field(&self.height, "Video height")?;
        let fps = parse_u32_field(&self.fps, "FPS")?;
        let bitrate_bps = parse_mbps_to_bps(&self.bitrate_mbps)?;
        let gop_secs = parse_u32_field(&self.gop_secs, "GOP interval")?;
        let monitor_index = parse_u32_field(&self.monitor_index, "Monitor index")?;
        let duration_secs = parse_u32_field(&self.duration_secs, "Replay duration")?;

        let output_dir_trimmed = self.output_dir.trim();
        if output_dir_trimmed.is_empty() {
            return Err("Output directory cannot be empty".to_string());
        }

        let prefix_trimmed = self.filename_prefix.trim();
        if prefix_trimmed.is_empty() {
            return Err("Filename prefix cannot be empty".to_string());
        }
        if prefix_trimmed.chars().any(|c| {
            matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control()
        }) {
            return Err("Filename prefix contains invalid path characters".to_string());
        }

        let hotkey = self.build_hotkey();
        hotkey.validate().map_err(|e| e.to_string())?;

        let mut cfg = self.base.clone();
        cfg.video.width = width;
        cfg.video.height = height;
        cfg.video.fps = fps;
        cfg.video.bitrate_bps = bitrate_bps;
        cfg.video.gop_secs = gop_secs;
        cfg.video.monitor_index = monitor_index;

        cfg.buffer.duration_secs = duration_secs;
        cfg.output.dir = PathBuf::from(output_dir_trimmed);
        cfg.output.filename_prefix = prefix_trimmed.to_string();

        cfg.hotkey = hotkey;

        cfg.audio.enabled = self.audio_enabled;
        cfg.audio.bitrate_bps = self.audio_bitrate_kbps.saturating_mul(1_000);
        cfg.audio.sample_rate = self.audio_sample_rate;
        cfg.audio.mic_enabled = self.mic_enabled;
        cfg.audio.mic_device_id = self
            .mic_device_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        cfg.audio.mic_volume = (self.mic_volume * 100.0).round() / 100.0;

        cfg.notify.chime = self.chime_enabled;
        cfg.notify.chime_volume = (self.chime_volume * 100.0).round() / 100.0;

        cfg.validate().map_err(|e| e.to_string())?;
        Ok(cfg)
    }

    /// Returns `true` if the current form differs from the last saved/loaded `Config`
    /// (or contains invalid edits).
    pub fn is_dirty(&self) -> bool {
        match self.to_config() {
            Ok(current) => !configs_equivalent(&current, &self.base),
            Err(_) => true,
        }
    }
}

fn configs_equivalent(a: &Config, b: &Config) -> bool {
    a.video == b.video
        && a.audio.enabled == b.audio.enabled
        && a.audio.sample_rate == b.audio.sample_rate
        && a.audio.channels == b.audio.channels
        && a.audio.bitrate_bps == b.audio.bitrate_bps
        && a.audio.mic_enabled == b.audio.mic_enabled
        && a.audio.mic_device_id == b.audio.mic_device_id
        && (a.audio.mic_volume - b.audio.mic_volume).abs() < 0.005
        && a.audio.tracks == b.audio.tracks
        && a.buffer == b.buffer
        && a.output == b.output
        && normalize_hotkey(&a.hotkey) == normalize_hotkey(&b.hotkey)
        && a.notify.chime == b.notify.chime
        && (a.notify.chime_volume - b.notify.chime_volume).abs() < 0.005
}

fn normalize_hotkey(hk: &HotkeyConfig) -> (bool, bool, bool, bool, String) {
    let mut alt = false;
    let mut ctrl = false;
    let mut shift = false;
    let mut win = false;
    for m in &hk.modifiers {
        match m.trim().to_ascii_lowercase().as_str() {
            "alt" => alt = true,
            "ctrl" | "control" => ctrl = true,
            "shift" => shift = true,
            "win" | "windows" | "super" | "meta" => win = true,
            _ => {}
        }
    }
    (ctrl, alt, shift, win, hk.key.trim().to_ascii_uppercase())
}

fn parse_u32_field(raw: &str, label: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} cannot be empty"));
    }
    trimmed
        .parse::<u32>()
        .map_err(|_| format!("{label} must be a whole number"))
}

pub fn format_mbps(bitrate_bps: u32) -> String {
    if bitrate_bps % 1_000_000 == 0 {
        format!("{}", bitrate_bps / 1_000_000)
    } else {
        let mbps = bitrate_bps as f64 / 1_000_000.0;
        let s = format!("{mbps:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

pub fn parse_mbps_to_bps(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Bitrate cannot be empty".to_string());
    }
    let mbps: f64 = trimmed
        .parse()
        .map_err(|_| "Bitrate (Mbps) must be a valid number".to_string())?;
    if !mbps.is_finite() || mbps < 0.1 || mbps > 200.0 {
        return Err("Bitrate must be between 0.1 and 200 Mbps".to_string());
    }
    Ok((mbps * 1_000_000.0).round() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kripp_shared::config::{AudioSourceKind, AudioTrackConfig};

    #[test]
    fn round_trip_default_config_is_clean() {
        let cfg = Config::default();
        let form = ConfigForm::from_config(&cfg);
        assert!(!form.is_dirty());
        assert_eq!(form.width, "1920");
        assert_eq!(form.height, "1080");
        assert_eq!(form.fps, "60");
        assert_eq!(form.bitrate_mbps, "18");
        assert_eq!(form.gop_secs, "1");
        assert_eq!(form.monitor_index, "0");
        assert_eq!(form.duration_secs, "30");
        assert_eq!(form.output_dir, r"D:\Clips");
        assert_eq!(form.filename_prefix, "kripp");
        assert!(form.mod_alt);
        assert!(!form.mod_ctrl);
        assert_eq!(form.hotkey_key, "T");
        assert_eq!(form.hotkey_preview().unwrap(), "Alt+T");

        let built = form.to_config().unwrap();
        assert_eq!(built, cfg);
    }

    #[test]
    fn preserves_untouched_advanced_fields() {
        let mut cfg = Config::default();
        cfg.video.prefer_hardware = false;
        cfg.buffer.keyframe_margin_secs = 4;
        cfg.audio.channels = 1;
        cfg.audio.tracks.push(AudioTrackConfig {
            track_id: 1,
            name: "Mic".into(),
            source: AudioSourceKind::Microphone,
            enabled: true,
            target: Some("USB Mic".into()),
        });

        let mut form = ConfigForm::from_config(&cfg);
        form.set_duration(60);
        assert!(form.is_dirty());

        let updated = form.to_config().unwrap();
        assert_eq!(updated.buffer.duration_secs, 60);
        assert!(!updated.video.prefer_hardware);
        assert_eq!(updated.buffer.keyframe_margin_secs, 4);
        assert_eq!(updated.audio.channels, 1);
        assert_eq!(updated.audio.tracks.len(), 2);
        assert_eq!(updated.audio.tracks[1].name, "Mic");
    }

    #[test]
    fn presets_update_fields_and_dirty_state() {
        let cfg = Config::default();
        let mut form = ConfigForm::from_config(&cfg);

        form.set_resolution(2560, 1440);
        form.set_fps(120);
        form.set_duration(15);
        assert_eq!(form.current_resolution(), Some((2560, 1440)));
        assert_eq!(form.current_fps(), Some(120));
        assert_eq!(form.current_duration(), Some(15));
        assert!(form.is_dirty());

        let built = form.to_config().unwrap();
        assert_eq!(built.video.width, 2560);
        assert_eq!(built.video.height, 1440);
        assert_eq!(built.video.fps, 120);
        assert_eq!(built.buffer.duration_secs, 15);

        form.mark_saved(&built);
        assert!(!form.is_dirty());

        form.reset_to_defaults();
        assert!(form.is_dirty());
        let reset_cfg = form.to_config().unwrap();
        assert_eq!(reset_cfg.video.width, 1920);
        assert_eq!(reset_cfg.video.fps, 60);
        assert_eq!(reset_cfg.buffer.duration_secs, 30);
    }

    #[test]
    fn bitrate_mbps_formatting_and_parsing() {
        assert_eq!(format_mbps(18_000_000), "18");
        assert_eq!(format_mbps(12_500_000), "12.5");
        assert_eq!(format_mbps(2_250_000), "2.25");

        assert_eq!(parse_mbps_to_bps("18").unwrap(), 18_000_000);
        assert_eq!(parse_mbps_to_bps("12.5").unwrap(), 12_500_000);
        assert!(parse_mbps_to_bps("0").is_err());
        assert!(parse_mbps_to_bps("-5").is_err());
        assert!(parse_mbps_to_bps("250").is_err());
        assert!(parse_mbps_to_bps("abc").is_err());
    }

    #[test]
    fn hotkey_modifiers_normalization_and_validation() {
        let mut cfg = Config::default();
        cfg.hotkey = HotkeyConfig {
            modifiers: vec!["Control".into(), "Windows".into()],
            key: "f10".into(),
        };
        let mut form = ConfigForm::from_config(&cfg);
        assert!(form.mod_ctrl);
        assert!(form.mod_win);
        assert!(!form.mod_alt);
        assert!(!form.mod_shift);
        assert!(!form.is_dirty());
        assert_eq!(form.hotkey_preview().unwrap(), "Ctrl+Win+F10");

        form.hotkey_key = "INVALID_KEY".into();
        assert!(form.hotkey_preview().is_err());
        assert!(form.to_config().is_err());
        assert!(form.is_dirty());
    }

    #[test]
    fn rejects_invalid_video_output_and_buffer_inputs() {
        let cfg = Config::default();

        // Odd width rejected by Config::validate
        let mut f = ConfigForm::from_config(&cfg);
        f.width = "1921".into();
        assert!(f.to_config().is_err());

        // Out-of-range FPS
        let mut f = ConfigForm::from_config(&cfg);
        f.fps = "300".into();
        assert!(f.to_config().is_err());

        // Non-numeric duration
        let mut f = ConfigForm::from_config(&cfg);
        f.duration_secs = "thirty".into();
        assert!(f.to_config().is_err());

        // Duration > 300
        let mut f = ConfigForm::from_config(&cfg);
        f.duration_secs = "600".into();
        assert!(f.to_config().is_err());

        // Empty output dir
        let mut f = ConfigForm::from_config(&cfg);
        f.output_dir = "   ".into();
        assert!(f.to_config().is_err());

        // Invalid filename prefix characters
        let mut f = ConfigForm::from_config(&cfg);
        f.filename_prefix = "bad/prefix".into();
        assert!(f.to_config().is_err());
    }

    #[test]
    fn audio_and_notify_mapping() {
        let mut form = ConfigForm::from_config(&Config::default());
        form.audio_enabled = false;
        form.audio_bitrate_kbps = 256;
        form.audio_sample_rate = 44_100;
        form.chime_enabled = false;
        form.chime_volume = 0.72;

        let built = form.to_config().unwrap();
        assert!(!built.audio.enabled);
        assert_eq!(built.audio.bitrate_bps, 256_000);
        assert_eq!(built.audio.sample_rate, 44_100);
        assert!(!built.notify.chime);
        assert!((built.notify.chime_volume - 0.72).abs() < 1e-5);
    }

    #[test]
    fn mic_settings_round_trip_and_validation() {
        let mut cfg = Config::default();
        assert!(!cfg.audio.mic_enabled);
        assert_eq!(cfg.audio.mic_device_id, None);
        assert!((cfg.audio.mic_volume - 1.0).abs() < 1e-5);

        let mut form = ConfigForm::from_config(&cfg);
        assert!(!form.is_dirty());

        // Enable mic, pick specific device, boost gain to 150%
        form.mic_enabled = true;
        form.mic_device_id = Some("{0.0.1.00000000}.{abc-123}".to_string());
        form.mic_volume = 1.5;
        assert!(form.is_dirty());

        let built = form.to_config().unwrap();
        assert!(built.audio.mic_enabled);
        assert_eq!(
            built.audio.mic_device_id.as_deref(),
            Some("{0.0.1.00000000}.{abc-123}")
        );
        assert!((built.audio.mic_volume - 1.5).abs() < 1e-5);

        // Mark saved -> clean, and round-trip from_config stays clean
        form.mark_saved(&built);
        assert!(!form.is_dirty());
        let reloaded = ConfigForm::from_config(&built);
        assert!(!reloaded.is_dirty());
        assert!(reloaded.mic_enabled);
        assert_eq!(reloaded.mic_device_id, built.audio.mic_device_id);
        assert!((reloaded.mic_volume - 1.5).abs() < 1e-5);

        // Whitespace-only device ID normalizes to None (system default)
        form.mic_device_id = Some("   ".to_string());
        let norm = form.to_config().unwrap();
        assert_eq!(norm.audio.mic_device_id, None);

        // Out-of-range mic volume is rejected by Config::validate
        form.mic_volume = 2.5;
        assert!(form.to_config().is_err());

        form.mic_volume = -0.1;
        assert!(form.to_config().is_err());

        // Reset restores mic defaults
        cfg.audio.mic_enabled = true;
        cfg.audio.mic_volume = 1.75;
        let mut f2 = ConfigForm::from_config(&cfg);
        f2.reset_to_defaults();
        assert!(!f2.mic_enabled);
        assert_eq!(f2.mic_device_id, None);
        assert!((f2.mic_volume - 1.0).abs() < 1e-5);
    }
}
