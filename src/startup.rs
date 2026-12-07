//! "Launch on startup": HKCU\Software\Microsoft\Windows\CurrentVersion\Run, value "lidless"
//! = "\"<full exe path>\"" (same name and format as the C# app).

use crate::win::{Res, error_message, wide};
use std::os::windows::ffi::OsStrExt;
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SAM_FLAGS, REG_SZ, RegCloseKey,
    RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const VALUE_NAME: &str = "lidless";

/// Open registry key, closed on drop.
struct Key(HKEY);

impl Key {
    fn open_run(access: REG_SAM_FLAGS) -> Res<Self> {
        let subkey = wide(RUN_KEY);
        let mut hkey: HKEY = std::ptr::null_mut();
        // SAFETY: subkey is NUL-terminated and hkey is a valid out-pointer.
        let code = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, access, &mut hkey) };
        if code == ERROR_SUCCESS { Ok(Self(hkey)) } else { Err(error_message(code)) }
    }

    /// Whether the value exists (any type), like `GetValue(name) is not null`.
    fn has_value(&self, name: &[u16]) -> bool {
        // SAFETY: self.0 is an open key; name is NUL-terminated; null type/data/size
        // pointers are allowed and just test for existence.
        let code = unsafe {
            RegQueryValueExW(
                self.0,
                name.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        code == ERROR_SUCCESS
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: self.0 is an open key closed exactly once.
        unsafe { RegCloseKey(self.0) };
    }
}

/// `"<full exe path>"` as NUL-terminated UTF-16.
fn run_command() -> Res<Vec<u16>> {
    let exe = std::env::current_exe().map_err(|e| format!("Executable path unavailable: {e}"))?;
    let mut data = vec![u16::from(b'"')];
    data.extend(exe.as_os_str().encode_wide());
    data.push(u16::from(b'"'));
    data.push(0);
    Ok(data)
}

pub fn is_enabled() -> bool {
    Key::open_run(KEY_QUERY_VALUE).is_ok_and(|key| key.has_value(&wide(VALUE_NAME)))
}

/// Add the value if missing, delete it if present.
pub fn toggle() -> Res<()> {
    let key = Key::open_run(KEY_QUERY_VALUE | KEY_SET_VALUE)?;
    let name = wide(VALUE_NAME);
    let code = if key.has_value(&name) {
        // SAFETY: key is open with KEY_SET_VALUE; name is NUL-terminated.
        unsafe { RegDeleteValueW(key.0, name.as_ptr()) }
    } else {
        let data = run_command()?;
        // SAFETY: data is a NUL-terminated UTF-16 buffer; the byte count includes the NUL
        // as REG_SZ requires.
        unsafe {
            RegSetValueExW(
                key.0,
                name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr().cast(),
                (data.len() * 2) as u32,
            )
        }
    };
    if code == ERROR_SUCCESS { Ok(()) } else { Err(error_message(code)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_command_is_quoted_exe_path() {
        let data = run_command().unwrap();
        let text = String::from_utf16(&data[..data.len() - 1]).unwrap();
        let exe = std::env::current_exe().unwrap();
        assert_eq!(text, format!("\"{}\"", exe.display()));
        assert_eq!(data.last(), Some(&0));
    }

    /// Read-only: queries the Run key, never writes it.
    #[test]
    fn is_enabled_does_not_panic() {
        let _ = is_enabled();
    }
}
