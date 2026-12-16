use std::ffi::OsStr;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{GlobalFree, BOOL, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, ShellExecuteW,
    DROPFILES, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
    SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

/// Win32 standard clipboard format for a list of shell file paths (`CF_HDROP`).
const CF_HDROP: u32 = 15;

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

/// Opens the native Windows Vista+ folder picker (`IFileOpenDialog` with `FOS_PICKFOLDERS`).
/// Zero external dialog crates required.
pub fn pick_folder(initial_dir: Option<&Path>) -> Option<PathBuf> {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let should_uninit = hr.is_ok();

        let result = (|| -> Option<PathBuf> {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;

            if let Ok(mut options) = dialog.GetOptions() {
                options |= FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_NOCHANGEDIR;
                let _ = dialog.SetOptions(options);
            }

            let title = to_wide_null(OsStr::new("Select Output Folder"));
            let _ = dialog.SetTitle(PCWSTR(title.as_ptr()));

            if let Some(dir) = initial_dir.filter(|p| p.is_dir()) {
                let wide = to_wide_null(dir.as_os_str());
                if let Ok(folder_item) =
                    SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide.as_ptr()), None)
                {
                    let _ = dialog.SetFolder(&folder_item);
                }
            }

            if dialog.Show(HWND::default()).is_err() {
                return None;
            }

            let item = dialog.GetResult().ok()?;
            let raw_path = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path_str = raw_path.to_string().ok();
            CoTaskMemFree(Some(raw_path.0 as *const core::ffi::c_void));
            path_str.map(PathBuf::from)
        })();

        if should_uninit {
            CoUninitialize();
        }
        result
    }
}

/// Opens the given folder in Windows Explorer.
pub fn open_folder(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("Output directory is empty".to_string());
    }
    if !path.exists() {
        return Err(format!("Folder does not exist: {}", path.display()));
    }
    Command::new("explorer.exe")
        .arg(path)
        .spawn()
        .map_err(|e| format!("Failed to open Explorer: {e}"))?;
    Ok(())
}

/// Opens a file with its default Windows application via `ShellExecuteW`.
#[allow(dead_code)]
pub fn open_file(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("File does not exist: {}", path.display()));
    }
    let verb = to_wide_null(OsStr::new("open"));
    let file = to_wide_null(path.as_os_str());
    let res = unsafe {
        ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (res.0 as isize) <= 32 {
        return Err(format!("Failed to open file (code {})", res.0 as isize));
    }
    Ok(())
}

/// Places a single file path onto the Windows clipboard as `CF_HDROP`,
/// allowing the user to paste the file directly into Discord / Explorer via Ctrl+V.
pub fn copy_file_to_clipboard(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("File does not exist: {}", path.display()));
    }

    // Resolve to an absolute canonical-ish path (without \\?\ verbatim prefix that some apps dislike).
    let abs_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let clean_str = abs_path.to_string_lossy();
    let clean_str = clean_str.strip_prefix(r"\\?\").unwrap_or(&clean_str);

    // Double-null-terminated UTF-16 list required by DROPFILES (fWide = TRUE).
    let mut wide: Vec<u16> = OsStr::new(clean_str).encode_wide().collect();
    wide.push(0);
    wide.push(0);

    let header_size = size_of::<DROPFILES>();
    let total_bytes = header_size + wide.len() * size_of::<u16>();

    unsafe {
        let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total_bytes)
            .map_err(|e| format!("GlobalAlloc failed: {e}"))?;

        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            return Err("GlobalLock failed".to_string());
        }

        let df = DROPFILES {
            pFiles: header_size as u32,
            pt: Default::default(),
            fNC: BOOL(0),
            fWide: BOOL(1),
        };
        std::ptr::copy_nonoverlapping(&df as *const DROPFILES as *const u8, ptr, header_size);
        std::ptr::copy_nonoverlapping(
            wide.as_ptr() as *const u8,
            ptr.add(header_size),
            wide.len() * size_of::<u16>(),
        );
        let _ = GlobalUnlock(hmem);

        if OpenClipboard(HWND::default()).is_err() {
            let _ = GlobalFree(hmem);
            return Err("OpenClipboard failed (clipboard busy)".to_string());
        }

        let set_res = (|| -> Result<(), String> {
            EmptyClipboard().map_err(|e| format!("EmptyClipboard failed: {e}"))?;
            SetClipboardData(CF_HDROP, HANDLE(hmem.0))
                .map_err(|e| format!("SetClipboardData(CF_HDROP) failed: {e}"))?;
            Ok(())
        })();

        let _ = CloseClipboard();

        if set_res.is_err() {
            let _ = GlobalFree(hmem);
        }
        set_res
    }
}

const RUN_REG_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE_NAME: &str = "KRIPP";

/// Checks whether `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\KRIPP` is registered.
pub fn is_kripp_startup_enabled() -> bool {
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    };

    let subkey: Vec<u16> = OsStr::new(RUN_REG_PATH)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let val_name: Vec<u16> = OsStr::new(RUN_VALUE_NAME)
        .encode_wide()
        .chain(Some(0))
        .collect();

    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let exists = RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            None,
            None,
            None,
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        exists
    }
}

/// Registers or removes `kripp.exe` (sibling of `kropp.exe`) in `HKCU\...\Run` for Windows startup.
pub fn set_kripp_startup_enabled(enable: bool) -> Result<(), String> {
    use windows::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_SET_VALUE, REG_SZ,
    };

    let subkey: Vec<u16> = OsStr::new(RUN_REG_PATH)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let val_name: Vec<u16> = OsStr::new(RUN_VALUE_NAME)
        .encode_wide()
        .chain(Some(0))
        .collect();

    unsafe {
        let mut hkey = HKEY::default();
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        )
        .ok()
        .map_err(|e| format!("Failed to open Run registry key: {e}"))?;

        let res = if enable {
            let kripp_path = kripp_shared::ipc::sibling_exe_path("kripp.exe")
                .ok_or_else(|| "Could not locate kripp.exe".to_string())?;
            let quoted = format!("\"{}\"", kripp_path.to_string_lossy());
            let data_u16: Vec<u16> = OsStr::new(&quoted)
                .encode_wide()
                .chain(Some(0))
                .collect();
            let bytes = std::slice::from_raw_parts(
                data_u16.as_ptr() as *const u8,
                data_u16.len() * size_of::<u16>(),
            );
            RegSetValueExW(hkey, PCWSTR(val_name.as_ptr()), 0, REG_SZ, Some(bytes))
                .ok()
                .map_err(|e| format!("Failed to register startup entry: {e}"))
        } else {
            let _ = RegDeleteValueW(hkey, PCWSTR(val_name.as_ptr()));
            Ok(())
        };

        let _ = RegCloseKey(hkey);
        res
    }
}
