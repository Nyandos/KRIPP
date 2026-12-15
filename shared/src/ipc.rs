use anyhow::{anyhow, Context, Result};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::Command;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, PostMessageW, SetForegroundWindow, ShowWindow, SW_RESTORE, WM_APP,
};

/// Fixed Win32 window class name registered by KRIPP's hidden tray/hotkey window.
/// Used by KROPP for zero-overhead single-call `FindWindowW` discovery (0 threads, 0 ports).
pub const KRIPP_IPC_WINDOW_CLASS: &str = "KRIPP_IPC_WINDOW";

/// Fixed window title used by KROPP for single-instance detection and focus handoff.
pub const KROPP_WINDOW_TITLE: &str = "KROPP";

/// Custom Win32 message instructing KRIPP to hot-reload `kripp.toml`.
pub const WM_KRIPP_RELOAD: u32 = WM_APP + 10;

/// Custom Win32 message instructing KRIPP to immediately save the current replay buffer.
pub const WM_KRIPP_SAVE_CLIP: u32 = WM_APP + 11;

/// Custom Win32 message instructing KRIPP to exit cleanly.
pub const WM_KRIPP_QUIT: u32 = WM_APP + 12;

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// Find the running KRIPP IPC/tray window handle, if any.
pub fn find_kripp_window() -> Option<isize> {
    let class_w = to_wide_null(KRIPP_IPC_WINDOW_CLASS);
    let hwnd = unsafe { FindWindowW(PCWSTR(class_w.as_ptr()), PCWSTR::null()) }.ok()?;
    if hwnd.0.is_null() {
        None
    } else {
        Some(hwnd.0 as isize)
    }
}

/// Returns `true` if a live KRIPP instance is currently running with its IPC window active.
pub fn is_kripp_running() -> bool {
    find_kripp_window().is_some()
}

fn post_to_kripp(msg: u32) -> bool {
    let Some(raw_hwnd) = find_kripp_window() else {
        return false;
    };
    let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
    unsafe { PostMessageW(hwnd, msg, WPARAM(0), LPARAM(0)).is_ok() }
}

/// Notify a running KRIPP instance to hot-reload `kripp.toml`. Returns `true` if posted.
pub fn send_reload() -> bool {
    post_to_kripp(WM_KRIPP_RELOAD)
}

/// Notify a running KRIPP instance to save a clip immediately. Returns `true` if posted.
pub fn send_save_clip() -> bool {
    post_to_kripp(WM_KRIPP_SAVE_CLIP)
}

/// Notify a running KRIPP instance to quit cleanly. Returns `true` if posted.
pub fn send_quit() -> bool {
    post_to_kripp(WM_KRIPP_QUIT)
}

/// Find an existing top-level window by exact title, restore it if minimized, and bring it to focus.
/// Returns `true` if such a window was found.
pub fn focus_window_by_title(title: &str) -> bool {
    let title_w = to_wide_null(title);
    let Ok(hwnd) = (unsafe { FindWindowW(PCWSTR::null(), PCWSTR(title_w.as_ptr())) }) else {
        return false;
    };
    if hwnd.0.is_null() {
        return false;
    }
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetForegroundWindow(hwnd);
    }
    true
}

/// Resolve the path to a sibling executable (e.g. `"kropp.exe"` or `"kripp.exe"`) next to the
/// currently running binary.
pub fn sibling_exe_path(exe_name: &str) -> Option<PathBuf> {
    let cur = std::env::current_exe().ok()?;
    let dir = cur.parent()?;
    Some(dir.join(exe_name))
}

/// Launch a sibling executable (e.g. `"kropp.exe"` or `"kripp.exe"`) detached next to the current binary.
pub fn launch_sibling_exe(exe_name: &str) -> Result<()> {
    let path = sibling_exe_path(exe_name)
        .ok_or_else(|| anyhow!("failed to resolve executable directory for '{exe_name}'"))?;
    if !path.exists() {
        return Err(anyhow!(
            "sibling executable not found at {}",
            path.display()
        ));
    }
    Command::new(&path)
        .spawn()
        .with_context(|| format!("failed to launch {}", path.display()))?;
    Ok(())
}

/// Default `kripp.toml` path located next to the current executable (`kripp.exe` / `kropp.exe`).
pub fn default_config_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("kripp.toml");
        }
    }
    PathBuf::from("kripp.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_message_constants_match_spec() {
        assert_eq!(KRIPP_IPC_WINDOW_CLASS, "KRIPP_IPC_WINDOW");
        assert_eq!(KROPP_WINDOW_TITLE, "KROPP");
        assert_eq!(WM_KRIPP_RELOAD, 0x8000 + 10);
        assert_eq!(WM_KRIPP_SAVE_CLIP, 0x8000 + 11);
        assert_eq!(WM_KRIPP_QUIT, 0x8000 + 12);
    }

    #[test]
    fn default_config_path_ends_with_kripp_toml() {
        let p = default_config_path();
        assert_eq!(p.file_name().and_then(|s| s.to_str()), Some("kripp.toml"));
    }

    #[test]
    fn sibling_exe_path_resolves_in_same_dir() {
        let p = sibling_exe_path("kropp.exe").unwrap();
        assert_eq!(p.file_name().and_then(|s| s.to_str()), Some("kropp.exe"));
        assert_eq!(p.parent(), std::env::current_exe().unwrap().parent());
    }

    #[test]
    fn focus_nonexistent_window_returns_false() {
        assert!(!focus_window_by_title("__KRIPP_DEFINITELY_DOES_NOT_EXIST_WINDOW__"));
    }
}
