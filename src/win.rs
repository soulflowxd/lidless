//! Small shared helpers for Win32 calls.

use std::path::PathBuf;
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::UI::WindowsAndMessaging::WM_APP;

/// Errors are plain messages shown to the user, as in the C# app.
pub type Res<T> = Result<T, String>;

/// Tray icon callback message (NOTIFYICONDATAW.uCallbackMessage).
pub const WM_APP_TRAY: u32 = WM_APP + 1;
/// Posted by the agent-detection thread; wParam = agent_worker::encode(result).
pub const WM_APP_AGENTS: u32 = WM_APP + 2;

/// NUL-terminated UTF-16 copy of `s`.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Message for a Win32 error code, like .NET's Win32Exception.Message.
pub fn error_message(code: u32) -> String {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        FORMAT_MESSAGE_FROM_SYSTEM, FORMAT_MESSAGE_IGNORE_INSERTS, FormatMessageW,
    };
    let mut buf = [0u16; 512];
    // SAFETY: buf is a valid writable buffer of the given length.
    let len = unsafe {
        FormatMessageW(
            FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS,
            std::ptr::null(),
            code,
            0,
            buf.as_mut_ptr(),
            buf.len() as u32,
            std::ptr::null(),
        )
    };
    let text = String::from_utf16_lossy(&buf[..len as usize]);
    let text = text.trim();
    if text.is_empty() { format!("Windows error {code}") } else { text.to_string() }
}

/// Message for GetLastError().
pub fn last_error() -> String {
    // SAFETY: GetLastError has no preconditions.
    error_message(unsafe { GetLastError() })
}

/// A known folder's path from the shell, not the environment: a launcher that strips
/// the environment must not move recovery.json to a folder the next launch won't read.
fn known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;
    let mut ptr: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: id is a valid GUID; ptr is a valid out-pointer. The returned string is
    // NUL-terminated and freed with CoTaskMemFree exactly once (also on failure).
    unsafe {
        let hr = SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut ptr);
        let path = (hr >= 0 && !ptr.is_null()).then(|| {
            let len = (0..).take_while(|&i| *ptr.add(i) != 0).count();
            PathBuf::from(std::ffi::OsString::from_wide(std::slice::from_raw_parts(ptr, len)))
        });
        CoTaskMemFree(ptr.cast());
        path
    }
}

/// %LOCALAPPDATA%\lidless — the same folder the C# app used (Environment.GetFolderPath).
pub fn data_dir() -> PathBuf {
    use windows_sys::Win32::UI::Shell::FOLDERID_LocalAppData;
    let base = known_folder(&FOLDERID_LocalAppData)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir);
    base.join("lidless")
}

/// User profile folder (%USERPROFILE%).
pub fn home_dir() -> PathBuf {
    use windows_sys::Win32::UI::Shell::FOLDERID_Profile;
    known_folder(&FOLDERID_Profile)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #[test]
    fn data_dir_matches_local_app_data() {
        let expected = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap()).join("lidless");
        assert_eq!(super::data_dir(), expected);
    }
}
