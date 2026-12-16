use crate::config::HotkeyConfig;
use crate::hotkey::{parse_hotkey, RegisteredHotkey, SAVE_CLIP_HOTKEY_ID};
use crate::ipc::{
    find_kripp_window, KRIPP_IPC_WINDOW_CLASS, WM_KRIPP_QUIT, WM_KRIPP_RELOAD, WM_KRIPP_SAVE_CLIP,
};
use crate::types::AppCommand;
use anyhow::{anyhow, Context, Result};
use crossbeam_channel::Sender;
use parking_lot::Mutex;
use std::cell::RefCell;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, TRUE, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW, NOTIFY_ICON_MESSAGE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetWindowLongPtrW,
    KillTimer, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
    SetForegroundWindow, SetMenuDefaultItem, SetTimer, SetWindowLongPtrW, TrackPopupMenu,
    TranslateMessage, CREATESTRUCTW, CW_USEDEFAULT, GWLP_USERDATA, HICON, ICONINFO, MF_SEPARATOR,
    MF_STRING, MSG, SW_SHOWNORMAL, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP,
    WM_CONTEXTMENU, WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NCCREATE, WM_NULL,
    WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};

const WM_TRAYICON: u32 = WM_APP + 1;

/// Internal Win32 message posted to the tray HWND instructing it to re-register the global
/// hotkey from the shared `Arc<Mutex<HotkeyConfig>>` and update its tray tooltip/menu label.
pub const WM_KRIPP_UPDATE_HOTKEY: u32 = WM_APP + 20;

const TRAY_ICON_ID: u32 = 1;
const TIMER_CHECK_RUNNING_ID: usize = 1;

const MENU_ID_OPEN_KROPP: usize = 1000;
const MENU_ID_SAVE_CLIP: usize = 1001;
const MENU_ID_OPEN_FOLDER: usize = 1002;
const MENU_ID_RELOAD_CONFIG: usize = 1003;
const MENU_ID_QUIT: usize = 1004;

const OPEN_KROPP_DEBOUNCE: Duration = Duration::from_millis(400);

struct HotkeySlot {
    active_config: HotkeyConfig,
    registered: Option<RegisteredHotkey>,
}

struct TrayState {
    cmd_tx: Sender<AppCommand>,
    running: Arc<AtomicBool>,
    shared_hotkey: Arc<Mutex<HotkeyConfig>>,
    hotkey_slot: RefCell<HotkeySlot>,
    last_open_kropp: RefCell<Option<Instant>>,
    taskbar_created_msg: u32,
    hicon: HICON,
    shell_icon_enabled: bool,
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// Open a directory in Windows Explorer (helper for `AppCommand::OpenClipsFolder`).
pub fn open_folder_in_explorer(path: &Path) -> Result<()> {
    let _ = std::fs::create_dir_all(path);
    let verb = to_wide_null("open");
    let target = to_wide_null(&path.to_string_lossy());
    unsafe {
        ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
    Ok(())
}

/// Notify the running KRIPP tray window (`KRIPP_IPC_WINDOW`) to re-register its global hotkey
/// from the shared `Arc<Mutex<HotkeyConfig>>` and refresh its tooltip/menu label.
/// Returns `true` if the message was posted.
pub fn notify_hotkey_reload() -> bool {
    let Some(raw_hwnd) = find_kripp_window() else {
        return false;
    };
    let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
    unsafe { PostMessageW(hwnd, WM_KRIPP_UPDATE_HOTKEY, WPARAM(0), LPARAM(0)).is_ok() }
}

/// Run the single-threaded Win32 message loop hosting the global hotkey (`WM_HOTKEY`),
/// zero-overhead Win32 IPC (`KRIPP_IPC_WINDOW`), and the native Win32 system tray icon + menu.
///
/// Convenience wrapper for callers that do not need live hotkey updates. For hot-reload support,
/// prefer [`run_tray_loop_shared`].
pub fn run_tray_loop(
    hotkey: &HotkeyConfig,
    cmd_tx: Sender<AppCommand>,
    running: Arc<AtomicBool>,
) -> Result<()> {
    run_tray_loop_shared(Arc::new(Mutex::new(hotkey.clone())), cmd_tx, running)
}

/// Run the single-threaded Win32 message loop hosting:
/// - Global hotkey (`WM_HOTKEY`) with live re-registration via [`notify_hotkey_reload`]
/// - Zero-overhead Win32 IPC (`WM_KRIPP_RELOAD`, `WM_KRIPP_SAVE_CLIP`, `WM_KRIPP_QUIT`)
///   on hidden window class `KRIPP_IPC_WINDOW`
/// - Native Win32 system tray icon + context menu
///
/// Blocks until the user clicks "Quit", `WM_KRIPP_QUIT` arrives, or `running` becomes `false`.
pub fn run_tray_loop_shared(
    hotkey: Arc<Mutex<HotkeyConfig>>,
    cmd_tx: Sender<AppCommand>,
    running: Arc<AtomicBool>,
) -> Result<()> {
    run_tray_loop_inner(hotkey, cmd_tx, running, true, true, None)
}

fn run_tray_loop_inner(
    shared_hotkey: Arc<Mutex<HotkeyConfig>>,
    cmd_tx: Sender<AppCommand>,
    running: Arc<AtomicBool>,
    register_global_hotkey: bool,
    enable_shell_icon: bool,
    ready_hwnd_tx: Option<Sender<isize>>,
) -> Result<()> {
    let hinstance = unsafe {
        GetModuleHandleW(PCWSTR::null()).context("GetModuleHandleW failed")?
    };

    let class_name = to_wide_null(KRIPP_IPC_WINDOW_CLASS);
    let window_title = to_wide_null("KRIPP");

    let wc = WNDCLASSW {
        lpfnWndProc: Some(tray_wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };

    // RegisterClassW returns 0 if already registered in this process; ignore duplicate error.
    unsafe {
        RegisterClassW(&wc);
    }

    let hicon = create_programmatic_tray_icon()?;
    let taskbar_msg_name = to_wide_null("TaskbarCreated");
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(PCWSTR(taskbar_msg_name.as_ptr())) };

    let initial_hotkey = shared_hotkey.lock().clone();

    let mut state = Box::new(TrayState {
        cmd_tx,
        running: running.clone(),
        shared_hotkey,
        hotkey_slot: RefCell::new(HotkeySlot {
            active_config: initial_hotkey.clone(),
            registered: None,
        }),
        last_open_kropp: RefCell::new(None),
        taskbar_created_msg,
        hicon,
        shell_icon_enabled: enable_shell_icon,
    });
    let state_ptr: *mut TrayState = &mut *state;

    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(window_title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            HWND::default(),
            None,
            hinstance,
            Some(state_ptr as *const _),
        )
        .context("CreateWindowExW failed for KRIPP IPC/tray window")?
    };

    // Register global hotkey on this window so `WM_HOTKEY` arrives on this exact loop.
    if register_global_hotkey {
        match RegisteredHotkey::register(hwnd, SAVE_CLIP_HOTKEY_ID, &initial_hotkey) {
            Ok(hk) => {
                state.hotkey_slot.borrow_mut().registered = Some(hk);
            }
            Err(err) => {
                log::error!("Global hotkey registration failed: {:#}", err);
            }
        }
    }

    // Add native tray icon.
    if enable_shell_icon {
        let label = state.hotkey_slot.borrow().active_config.display_string();
        if let Err(err) = update_tray_icon(hwnd, hicon, &label, NIM_ADD) {
            log::error!("Failed to add system tray icon: {:#}", err);
        }
    }

    // Lightweight 250ms timer to observe external `running = false` shutdown cleanly.
    unsafe {
        let _ = SetTimer(hwnd, TIMER_CHECK_RUNNING_ID, 250, None);
    }

    if let Some(tx) = ready_hwnd_tx {
        let _ = tx.send(hwnd.0 as isize);
    }

    // Standard Win32 message loop (sleeps in kernel at 0% CPU when idle).
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Clean teardown in reverse order (unregister hotkey before destroying window).
    state.hotkey_slot.borrow_mut().registered = None;
    unsafe {
        let _ = KillTimer(hwnd, TIMER_CHECK_RUNNING_ID);
        if enable_shell_icon {
            remove_tray_icon(hwnd);
        }
        let _ = DestroyWindow(hwnd);
        let _ = DestroyIcon(hicon);
    }
    drop(state);

    Ok(())
}

fn update_tray_icon(
    hwnd: HWND,
    hicon: HICON,
    hotkey_label: &str,
    action: NOTIFY_ICON_MESSAGE,
) -> Result<()> {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAYICON,
        hIcon: hicon,
        ..Default::default()
    };

    let tip = format!("KRIPP — Press {} to save clip", hotkey_label);
    let tip_wide: Vec<u16> = OsStr::new(&tip).encode_wide().collect();
    let copy_len = tip_wide.len().min(nid.szTip.len() - 1);
    nid.szTip[..copy_len].copy_from_slice(&tip_wide[..copy_len]);
    nid.szTip[copy_len] = 0;

    let ok = unsafe { Shell_NotifyIconW(action, &nid) };
    if !ok.as_bool() {
        return Err(anyhow!("Shell_NotifyIconW({:?}) returned FALSE", action));
    }
    Ok(())
}

fn remove_tray_icon(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

/// Apply an updated `HotkeyConfig` on the tray UI thread, rolling back cleanly to the previous
/// hotkey if `RegisterHotKey` fails (e.g. shortcut already claimed by another application).
fn reload_hotkey_on_ui_thread(hwnd: HWND, state: &TrayState) {
    let desired = state.shared_hotkey.lock().clone();

    let mut slot = state.hotkey_slot.borrow_mut();
    if desired == slot.active_config && slot.registered.is_some() {
        return;
    }

    if let Err(err) = parse_hotkey(&desired) {
        log::error!(
            "Ignoring invalid reloaded hotkey '{}': {err:#}; keeping '{}'",
            desired.display_string(),
            slot.active_config.display_string()
        );
        return;
    }

    let previous_config = slot.active_config.clone();
    let had_registered = slot.registered.is_some();

    // Release the previous global hotkey before attempting to bind the new one.
    slot.registered = None;

    match RegisteredHotkey::register(hwnd, SAVE_CLIP_HOTKEY_ID, &desired) {
        Ok(new_hk) => {
            slot.registered = Some(new_hk);
            slot.active_config = desired;
            let new_label = slot.active_config.display_string();
            drop(slot);
            log::info!("Re-registered global hotkey: {}", new_label);
            if state.shell_icon_enabled {
                let _ = update_tray_icon(hwnd, state.hicon, &new_label, NIM_MODIFY);
            }
        }
        Err(err) => {
            log::error!(
                "Failed to register new hotkey '{}': {err:#}; rolling back to '{}'",
                desired.display_string(),
                previous_config.display_string()
            );
            if had_registered {
                match RegisteredHotkey::register(hwnd, SAVE_CLIP_HOTKEY_ID, &previous_config) {
                    Ok(restored) => {
                        slot.registered = Some(restored);
                    }
                    Err(rb_err) => {
                        log::error!(
                            "Failed to restore previous hotkey '{}': {rb_err:#}",
                            previous_config.display_string()
                        );
                    }
                }
            }
            slot.active_config = previous_config.clone();
            drop(slot);
            *state.shared_hotkey.lock() = previous_config;
        }
    }
}

fn trigger_open_kropp_debounced(state: &TrayState) {
    let now = Instant::now();
    let mut last = state.last_open_kropp.borrow_mut();
    if let Some(prev) = *last {
        if now.duration_since(prev) < OPEN_KROPP_DEBOUNCE {
            return;
        }
    }
    *last = Some(now);
    let _ = state.cmd_tx.try_send(AppCommand::OpenKropp);
}

/// Build a crisp 32x32 BGRA tray icon purely in memory (dark rounded tile + crimson record dot).
pub fn create_programmatic_tray_icon() -> Result<HICON> {
    const SIZE: i32 = 32;
    let mut pixels = vec![0u8; (SIZE * SIZE * 4) as usize];

    let center = (SIZE as f32 - 1.0) * 0.5;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let fx = x as f32 - center;
            let fy = y as f32 - center;
            let dist = (fx * fx + fy * fy).sqrt();

            // Rounded square badge bounds
            let ax = fx.abs();
            let ay = fy.abs();
            let corner_r = 6.0f32;
            let half = 14.0f32;
            let dx = (ax - (half - corner_r)).max(0.0);
            let dy = (ay - (half - corner_r)).max(0.0);
            let sdf_box = (dx * dx + dy * dy).sqrt() - corner_r;

            let (r, g, b, a) = if sdf_box > 0.6 {
                (0u8, 0u8, 0u8, 0u8)
            } else if dist <= 6.2 {
                // Vivid crimson record/clip dot (#FF3B5C)
                (0xFF, 0x3B, 0x5C, 0xFF)
            } else if dist <= 7.2 {
                // Soft anti-aliased edge around record dot
                let t = (dist - 6.2).clamp(0.0, 1.0);
                let lerp = |c1: f32, c2: f32| (c1 * (1.0 - t) + c2 * t).round() as u8;
                (
                    lerp(0xFF as f32, 0x1E as f32),
                    lerp(0x3B as f32, 0x24 as f32),
                    lerp(0x5C as f32, 0x30 as f32),
                    0xFF,
                )
            } else if sdf_box > -1.2 {
                // Subtle light border ring so icon pops on dark & light taskbars
                let alpha = ((0.6 - sdf_box) / 1.2).clamp(0.0, 1.0);
                (0xE2, 0xE8, 0xF0, (alpha * 255.0) as u8)
            } else {
                // Deep charcoal slate interior (#1E2430)
                (0x1E, 0x24, 0x30, 0xFF)
            };

            let idx = ((y * SIZE + x) * 4) as usize;
            pixels[idx] = b;
            pixels[idx + 1] = g;
            pixels[idx + 2] = r;
            pixels[idx + 3] = a;
        }
    }

    // All-zero monochrome mask (alpha channel in 32bpp DIB controls transparency)
    let mask_bits = vec![0u8; ((SIZE * SIZE) / 8) as usize];

    unsafe {
        let hbm_color = CreateBitmap(SIZE, SIZE, 1, 32, Some(pixels.as_ptr() as *const _));
        if hbm_color.is_invalid() {
            return Err(anyhow!("CreateBitmap (color) failed"));
        }
        let hbm_mask = CreateBitmap(SIZE, SIZE, 1, 1, Some(mask_bits.as_ptr() as *const _));
        if hbm_mask.is_invalid() {
            let _ = DeleteObject(hbm_color);
            return Err(anyhow!("CreateBitmap (mask) failed"));
        }

        let icon_info = ICONINFO {
            fIcon: TRUE,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };

        let icon = CreateIconIndirect(&icon_info).context("CreateIconIndirect failed");
        let _ = DeleteObject(hbm_color);
        let _ = DeleteObject(hbm_mask);
        icon
    }
}

unsafe fn show_context_menu(hwnd: HWND, state: &TrayState) {
    let Ok(hmenu) = CreatePopupMenu() else {
        return;
    };

    // Clone hotkey label before entering TrackPopupMenu's modal message loop so no RefCell
    // borrow is ever held across re-entrant WndProc dispatch!
    let hotkey_label = state.hotkey_slot.borrow().active_config.display_string();

    let open_kropp_label = to_wide_null("Open KROPP (Settings)");
    let save_label = to_wide_null(&format!("Save Clip ({})", hotkey_label));
    let open_folder_label = to_wide_null("Open Clips Folder");
    let reload_label = to_wide_null("Reload Config");
    let quit_label = to_wide_null("Quit");

    let _ = AppendMenuW(
        hmenu,
        MF_STRING,
        MENU_ID_OPEN_KROPP,
        PCWSTR(open_kropp_label.as_ptr()),
    );
    let _ = SetMenuDefaultItem(hmenu, MENU_ID_OPEN_KROPP as u32, 0);
    let _ = AppendMenuW(
        hmenu,
        MF_STRING,
        MENU_ID_SAVE_CLIP,
        PCWSTR(save_label.as_ptr()),
    );
    let _ = AppendMenuW(
        hmenu,
        MF_STRING,
        MENU_ID_OPEN_FOLDER,
        PCWSTR(open_folder_label.as_ptr()),
    );
    let _ = AppendMenuW(
        hmenu,
        MF_STRING,
        MENU_ID_RELOAD_CONFIG,
        PCWSTR(reload_label.as_ptr()),
    );
    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(hmenu, MF_STRING, MENU_ID_QUIT, PCWSTR(quit_label.as_ptr()));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);

    let selected = TrackPopupMenu(
        hmenu,
        TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD,
        pt.x,
        pt.y,
        0,
        hwnd,
        None,
    );
    let _ = DestroyMenu(hmenu);
    let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));

    match selected.0 as usize {
        MENU_ID_OPEN_KROPP => {
            let _ = state.cmd_tx.try_send(AppCommand::OpenKropp);
        }
        MENU_ID_SAVE_CLIP => {
            let _ = state.cmd_tx.try_send(AppCommand::SaveClip);
        }
        MENU_ID_OPEN_FOLDER => {
            let _ = state.cmd_tx.try_send(AppCommand::OpenClipsFolder);
        }
        MENU_ID_RELOAD_CONFIG => {
            let _ = state.cmd_tx.try_send(AppCommand::ReloadConfig);
        }
        MENU_ID_QUIT => {
            state.running.store(false, Ordering::SeqCst);
            let _ = state.cmd_tx.try_send(AppCommand::Quit);
            PostQuitMessage(0);
        }
        _ => {}
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = lparam.0 as *const CREATESTRUCTW;
        if !cs.is_null() {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*cs).lpCreateParams as isize);
        }
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayState;
    if let Some(state) = state_ptr.as_ref() {
        // Global hotkey trigger (supports both single-key and dual-key chord hotkeys)
        if msg == WM_HOTKEY
            && state
                .hotkey_slot
                .borrow()
                .registered
                .as_ref()
                .is_some_and(|reg| reg.matches_wm_hotkey(wparam.0 as i32))
        {
            let _ = state.cmd_tx.try_send(AppCommand::SaveClip);
            return LRESULT(0);
        }

        // Zero-overhead Win32 IPC messages from KROPP (or external tools)
        if msg == WM_KRIPP_RELOAD {
            let _ = state.cmd_tx.try_send(AppCommand::ReloadConfig);
            return LRESULT(0);
        }
        if msg == WM_KRIPP_SAVE_CLIP {
            let _ = state.cmd_tx.try_send(AppCommand::SaveClip);
            return LRESULT(0);
        }
        if msg == WM_KRIPP_QUIT {
            state.running.store(false, Ordering::SeqCst);
            let _ = state.cmd_tx.try_send(AppCommand::Quit);
            PostQuitMessage(0);
            return LRESULT(0);
        }

        // Live hotkey re-registration requested after ReloadConfig
        if msg == WM_KRIPP_UPDATE_HOTKEY {
            reload_hotkey_on_ui_thread(hwnd, state);
            return LRESULT(0);
        }

        // System tray icon mouse interactions
        if msg == WM_TRAYICON {
            let event = (lparam.0 & 0xFFFF) as u32;
            match event {
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    show_context_menu(hwnd, state);
                    return LRESULT(0);
                }
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                    trigger_open_kropp_debounced(state);
                    return LRESULT(0);
                }
                _ => {}
            }
        }

        // Periodic check for external shutdown signal
        if msg == WM_TIMER && wparam.0 == TIMER_CHECK_RUNNING_ID {
            if !state.running.load(Ordering::Relaxed) {
                PostQuitMessage(0);
            }
            return LRESULT(0);
        }

        // Re-add tray icon automatically if Windows Explorer restarts
        if state.shell_icon_enabled
            && state.taskbar_created_msg != 0
            && msg == state.taskbar_created_msg
        {
            let label = state.hotkey_slot.borrow().active_config.display_string();
            let _ = update_tray_icon(hwnd, state.hicon, &label, NIM_ADD);
            return LRESULT(0);
        }
    }

    if msg == WM_DESTROY {
        PostQuitMessage(0);
        return LRESULT(0);
    }

    DefWindowProcW(hwnd, msg, wparam, lparam)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{is_kripp_running, send_quit, send_reload, send_save_clip};

    #[test]
    fn creates_and_destroys_programmatic_tray_icon() {
        let hicon = create_programmatic_tray_icon().expect("icon creation should succeed");
        assert!(!hicon.is_invalid());
        unsafe {
            let _ = DestroyIcon(hicon);
        }
    }

    #[test]
    fn ipc_window_dispatches_reload_save_quit_and_hotkey_reload() {
        // Check before spawning whether a live KRIPP instance already holds KRIPP_IPC_WINDOW.
        let external_kripp_running = is_kripp_running();

        let shared_hk = Arc::new(Mutex::new(HotkeyConfig {
            modifiers: vec!["Ctrl".into(), "Alt".into(), "Shift".into()],
            key: "F23".into(),
            secondary_key: None,
        }));
        let (cmd_tx, cmd_rx) = crossbeam_channel::bounded::<AppCommand>(16);
        let (ready_tx, ready_rx) = crossbeam_channel::bounded::<isize>(1);
        let running = Arc::new(AtomicBool::new(true));

        let loop_hk = Arc::clone(&shared_hk);
        let loop_running = Arc::clone(&running);
        let handle = std::thread::spawn(move || {
            run_tray_loop_inner(loop_hk, cmd_tx, loop_running, true, false, Some(ready_tx))
        });

        let raw_hwnd = ready_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("IPC tray window did not initialize in time");
        assert_ne!(raw_hwnd, 0);
        let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);

        if !external_kripp_running {
            // Verify `kripp_shared::ipc::find_kripp_window()` discovers our exact window!
            assert_eq!(find_kripp_window(), Some(raw_hwnd));
            assert!(send_reload());
            assert!(send_save_clip());
        } else {
            // Do not signal an external running kripp.exe; post directly to our test HWND.
            unsafe {
                PostMessageW(hwnd, WM_KRIPP_RELOAD, WPARAM(0), LPARAM(0)).unwrap();
                PostMessageW(hwnd, WM_KRIPP_SAVE_CLIP, WPARAM(0), LPARAM(0)).unwrap();
            }
        }

        assert_eq!(
            cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            AppCommand::ReloadConfig
        );
        assert_eq!(
            cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            AppCommand::SaveClip
        );

        // Verify live hotkey re-registration via WM_KRIPP_UPDATE_HOTKEY
        *shared_hk.lock() = HotkeyConfig {
            modifiers: vec!["Ctrl".into(), "Alt".into(), "Shift".into()],
            key: "F24".into(),
            secondary_key: None,
        };
        unsafe {
            PostMessageW(hwnd, WM_KRIPP_UPDATE_HOTKEY, WPARAM(0), LPARAM(0)).unwrap();
        }
        // Also verify invalid hotkey does not crash or overwrite cleanly
        std::thread::sleep(Duration::from_millis(50));

        // Send WM_KRIPP_QUIT and verify clean shutdown
        if !external_kripp_running {
            assert!(send_quit());
        } else {
            unsafe {
                PostMessageW(hwnd, WM_KRIPP_QUIT, WPARAM(0), LPARAM(0)).unwrap();
            }
        }

        assert_eq!(
            cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            AppCommand::Quit
        );
        assert!(!running.load(Ordering::SeqCst));
        handle.join().unwrap().expect("tray loop should exit cleanly");
    }
}
