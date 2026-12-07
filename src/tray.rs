//! Notification-area icon (Shell_NotifyIconW, version 4).

use crate::win::{WM_APP_TRAY, wide};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{LIM_SMALL, LoadIconMetric};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIM_SETVERSION, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, HICON, IDI_APPLICATION, LoadIconW};

const ICON_ID: u32 = 1;
/// Resource id of tray.ico in res/app.rc.
const TRAY_ICON_RESOURCE: usize = 2;

pub struct Tray {
    hwnd: HWND,
    icon: HICON,
    owns_icon: bool,
    tip: String,
}

fn copy_into(dst: &mut [u16], text: &str) {
    let src: Vec<u16> = text.encode_utf16().take(dst.len() - 1).collect();
    dst[..src.len()].copy_from_slice(&src);
    dst[src.len()] = 0;
}

impl Tray {
    pub fn new(hwnd: HWND) -> Self {
        let mut icon: HICON = std::ptr::null_mut();
        // SAFETY: valid module handle and out pointer; resource id passed as MAKEINTRESOURCE.
        let loaded = unsafe {
            LoadIconMetric(
                GetModuleHandleW(std::ptr::null()),
                TRAY_ICON_RESOURCE as *const u16,
                LIM_SMALL,
                &mut icon,
            )
        } >= 0;
        let owns_icon = loaded && !icon.is_null();
        if !owns_icon {
            // SAFETY: stock icon, never freed.
            icon = unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) };
        }
        let tray = Self { hwnd, icon, owns_icon, tip: "lidless".into() };
        tray.add();
        tray
    }

    fn data(&self) -> NOTIFYICONDATAW {
        // SAFETY: NOTIFYICONDATAW is plain data; all-zero is a valid starting value.
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = self.hwnd;
        nid.uID = ICON_ID;
        nid
    }

    /// Add the icon (also used after Explorer restarts: TaskbarCreated).
    pub fn add(&self) {
        let mut nid = self.data();
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        nid.uCallbackMessage = WM_APP_TRAY;
        nid.hIcon = self.icon;
        copy_into(&mut nid.szTip, &self.tip);
        // SAFETY: nid is fully initialised for these flags.
        unsafe {
            Shell_NotifyIconW(NIM_ADD, &nid);
            nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            Shell_NotifyIconW(NIM_SETVERSION, &nid);
        }
    }

    pub fn set_tip(&mut self, tip: &str) {
        if self.tip == tip {
            return;
        }
        self.tip = tip.to_string();
        let mut nid = self.data();
        nid.uFlags = NIF_TIP | NIF_SHOWTIP;
        copy_into(&mut nid.szTip, tip);
        // SAFETY: nid initialised for NIF_TIP.
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        let nid = self.data();
        // SAFETY: removes our own icon; the icon handle came from LoadIconMetric.
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &nid);
            if self.owns_icon {
                DestroyIcon(self.icon);
            }
        }
    }
}

/// Registered "TaskbarCreated" message id.
pub fn taskbar_created_message() -> u32 {
    // SAFETY: valid NUL-terminated string.
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) }
}
