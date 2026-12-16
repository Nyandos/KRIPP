use crate::config::HotkeyConfig;
use anyhow::{anyhow, Context, Result};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL,
    MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VK_DELETE, VK_END, VK_F1, VK_HOME, VK_INSERT, VK_NEXT,
    VK_NUMPAD0, VK_OEM_1, VK_OEM_2, VK_OEM_3, VK_OEM_4, VK_OEM_5, VK_OEM_6, VK_OEM_7,
    VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD, VK_OEM_PLUS, VK_PAUSE, VK_PRIOR, VK_SCROLL,
    VK_SNAPSHOT, VK_SPACE,
};

/// Win32 hotkey ID used for triggering a replay clip save.
pub const SAVE_CLIP_HOTKEY_ID: i32 = 1;

/// Parse a `HotkeyConfig` into Win32 `(HOT_KEY_MODIFIERS, virtual_key_code)`.
/// Always sets `MOD_NOREPEAT` so holding down the shortcut does not trigger repeated saves.
pub fn parse_hotkey(config: &HotkeyConfig) -> Result<(HOT_KEY_MODIFIERS, u32)> {
    let mut mods = MOD_NOREPEAT;
    for raw in &config.modifiers {
        let m = raw.trim().to_ascii_lowercase();
        match m.as_str() {
            "alt" => mods |= MOD_ALT,
            "ctrl" | "control" => mods |= MOD_CONTROL,
            "shift" => mods |= MOD_SHIFT,
            "win" | "windows" | "super" | "meta" => mods |= MOD_WIN,
            "" => {}
            other => return Err(anyhow!("unsupported hotkey modifier: '{}'", other)),
        }
    }

    let vk = parse_virtual_key(&config.key)?;
    Ok((mods, vk))
}

/// Convert a human-readable key name (e.g. `"T"`, `"F9"`, `"Space"`, `"0x54"`) to a Win32 VK code.
pub fn parse_virtual_key(key: &str) -> Result<u32> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("hotkey key name cannot be empty"));
    }

    let upper = trimmed.to_ascii_uppercase();

    // Single ASCII letter A-Z or digit 0-9 map directly to Win32 VK codes.
    if upper.len() == 1 {
        let ch = upper.as_bytes()[0];
        if ch.is_ascii_uppercase() || ch.is_ascii_digit() {
            return Ok(ch as u32);
        }
        return match ch as char {
            '-' => Ok(VK_OEM_MINUS.0 as u32),
            '=' | '+' => Ok(VK_OEM_PLUS.0 as u32),
            '[' => Ok(VK_OEM_4.0 as u32),
            ']' => Ok(VK_OEM_6.0 as u32),
            ';' => Ok(VK_OEM_1.0 as u32),
            '\'' => Ok(VK_OEM_7.0 as u32),
            ',' => Ok(VK_OEM_COMMA.0 as u32),
            '.' => Ok(VK_OEM_PERIOD.0 as u32),
            '/' => Ok(VK_OEM_2.0 as u32),
            '\\' => Ok(VK_OEM_5.0 as u32),
            '`' => Ok(VK_OEM_3.0 as u32),
            _ => Err(anyhow!("unsupported hotkey character: '{}'", trimmed)),
        };
    }

    // Function keys F1..F24
    if let Some(rest) = upper.strip_prefix('F') {
        if let Ok(num) = rest.parse::<u32>() {
            if (1..=24).contains(&num) {
                return Ok(VK_F1.0 as u32 + (num - 1));
            }
        }
    }

    // Numpad digits NUMPAD0..NUMPAD9
    if let Some(rest) = upper.strip_prefix("NUMPAD") {
        if let Ok(num) = rest.parse::<u32>() {
            if num <= 9 {
                return Ok(VK_NUMPAD0.0 as u32 + num);
            }
        }
    }

    // Hex virtual key code (e.g. "0x54")
    if let Some(hex) = upper.strip_prefix("0X") {
        if let Ok(vk) = u32::from_str_radix(hex, 16) {
            if (1..=0xFE).contains(&vk) {
                return Ok(vk);
            }
        }
    }

    match upper.as_str() {
        "SPACE" => Ok(VK_SPACE.0 as u32),
        "INSERT" | "INS" => Ok(VK_INSERT.0 as u32),
        "DELETE" | "DEL" => Ok(VK_DELETE.0 as u32),
        "HOME" => Ok(VK_HOME.0 as u32),
        "END" => Ok(VK_END.0 as u32),
        "PAGEUP" | "PGUP" => Ok(VK_PRIOR.0 as u32),
        "PAGEDOWN" | "PGDN" => Ok(VK_NEXT.0 as u32),
        "PAUSE" => Ok(VK_PAUSE.0 as u32),
        "PRINTSCREEN" | "PRTSC" | "SNAPSHOT" => Ok(VK_SNAPSHOT.0 as u32),
        "SCROLLLOCK" => Ok(VK_SCROLL.0 as u32),
        "MINUS" => Ok(VK_OEM_MINUS.0 as u32),
        "PLUS" | "EQUALS" => Ok(VK_OEM_PLUS.0 as u32),
        _ => Err(anyhow!("unsupported hotkey key name: '{}'", trimmed)),
    }
}

/// RAII wrapper around a Win32 global hotkey (single key or dual-key chord like `Alt+T+L`).
pub struct RegisteredHotkey {
    hwnd: HWND,
    id: i32,
    secondary_id: Option<i32>,
    primary_vk: u32,
    secondary_vk: Option<u32>,
}

impl RegisteredHotkey {
    pub fn register(hwnd: HWND, id: i32, config: &HotkeyConfig) -> Result<Self> {
        let (mods, vk1) = parse_hotkey(config)?;
        let vk2 = match config.normalized_secondary_key() {
            Some(k2) => {
                let parsed = parse_virtual_key(&k2)?;
                if parsed == vk1 {
                    return Err(anyhow!("secondary hotkey key must differ from primary key"));
                }
                Some(parsed)
            }
            None => None,
        };

        unsafe {
            RegisterHotKey(hwnd, id, mods, vk1).with_context(|| {
                format!(
                    "RegisterHotKey failed for '{}' (is another app already using this shortcut?)",
                    config.display_string()
                )
            })?;
        }

        let secondary_id = if let Some(vk2_val) = vk2 {
            let sec_id = id + 1;
            if let Err(err) = unsafe { RegisterHotKey(hwnd, sec_id, mods, vk2_val) } {
                unsafe {
                    let _ = UnregisterHotKey(hwnd, id);
                }
                return Err(err).with_context(|| {
                    format!(
                        "RegisterHotKey failed for secondary key in '{}'",
                        config.display_string()
                    )
                });
            }
            Some(sec_id)
        } else {
            None
        };

        Ok(Self {
            hwnd,
            id,
            secondary_id,
            primary_vk: vk1,
            secondary_vk: vk2,
        })
    }

    pub fn id(&self) -> i32 {
        self.id
    }

    /// Returns `true` if a `WM_HOTKEY` with `hotkey_id` satisfies this hotkey (including
    /// verifying the companion key is simultaneously held when a `secondary_key` is set).
    pub fn matches_wm_hotkey(&self, hotkey_id: i32) -> bool {
        match (self.secondary_id, self.secondary_vk) {
            (None, None) => hotkey_id == self.id,
            (Some(sec_id), Some(vk2)) => {
                if hotkey_id == self.id {
                    is_vk_pressed(vk2)
                } else if hotkey_id == sec_id {
                    is_vk_pressed(self.primary_vk)
                } else {
                    false
                }
            }
            _ => false,
        }
    }
}

fn is_vk_pressed(vk: u32) -> bool {
    let state = unsafe { GetAsyncKeyState(vk as i32) };
    (state as u16 & 0x8000) != 0
}

impl Drop for RegisteredHotkey {
    fn drop(&mut self) {
        unsafe {
            let _ = UnregisterHotKey(self.hwnd, self.id);
            if let Some(sec_id) = self.secondary_id {
                let _ = UnregisterHotKey(self.hwnd, sec_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_alt_t() {
        let cfg = HotkeyConfig::default();
        let (mods, vk) = parse_hotkey(&cfg).unwrap();
        assert_eq!(mods, MOD_ALT | MOD_NOREPEAT);
        assert_eq!(vk, b'T' as u32);
    }

    #[test]
    fn parses_multi_modifier_function_key() {
        let cfg = HotkeyConfig {
            modifiers: vec!["Ctrl".into(), "Shift".into()],
            key: "F10".into(),
            secondary_key: None,
        };
        let (mods, vk) = parse_hotkey(&cfg).unwrap();
        assert_eq!(mods, MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT);
        assert_eq!(vk, VK_F1.0 as u32 + 9);
    }

    #[test]
    fn rejects_invalid_modifier_or_key() {
        let bad_mod = HotkeyConfig {
            modifiers: vec!["Hyper".into()],
            key: "T".into(),
            secondary_key: None,
        };
        assert!(parse_hotkey(&bad_mod).is_err());

        let bad_key = HotkeyConfig {
            modifiers: vec!["Alt".into()],
            key: "NotARealKey".into(),
            secondary_key: None,
        };
        assert!(parse_hotkey(&bad_key).is_err());
    }
}
