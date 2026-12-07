#![windows_subsystem = "windows"]

mod agent_worker;
mod agents;
mod app;
mod battery;
mod controller;
mod menu;
mod power;
mod prefs;
mod recovery;
mod startup;
mod thermal;
mod tray;
mod win;

use std::sync::atomic::{AtomicU32, Ordering};
use win::{WM_APP_AGENTS, WM_APP_TRAY, wide};
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MB_ICONWARNING,
    MSG, PBT_APMPOWERSTATUSCHANGE, PostQuitMessage, RegisterClassExW, TranslateMessage,
    WM_CONTEXTMENU, WM_DESTROY, WM_ENDSESSION, WM_POWERBROADCAST, WM_TIMER, WNDCLASSEXW,
    WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};

static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

fn main() {
    // args_os: std::env::args() panics (and panic = abort) on non-Unicode arguments.
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    // Watchdog mode: a separate (tiny) process that survives a tray crash or force-quit.
    if args.len() == 4 && args[1] == "--watch" {
        if let Some(parent) = args[2].to_str().and_then(|s| s.parse::<u32>().ok()) {
            recovery::run_watch(parent, &args[3]);
        }
        return;
    }

    // Single instance. The handle stays open for the life of the process.
    // SAFETY: valid NUL-terminated name.
    let _mutex = unsafe { CreateMutexW(std::ptr::null(), 1, wide("Local\\lidless-tray").as_ptr()) };
    // SAFETY: no preconditions.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return;
    }

    recovery::guard_marker::lock_if_marked();
    if let Err(e) = recovery::restore() {
        controller::message_box(
            &format!("Could not restore the previous lid setting: {e}"),
            "lidless recovery",
            MB_ICONWARNING,
        );
    }

    let Some(hwnd) = create_window() else {
        controller::message_box(&format!("Could not start lidless: {}", win::last_error()), "lidless", MB_ICONWARNING);
        return;
    };
    TASKBAR_CREATED.store(tray::taskbar_created_message(), Ordering::Relaxed);
    controller::init(hwnd);

    // SAFETY: standard message loop.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Hidden top-level window (never shown). Not message-only, because message-only windows
/// miss broadcasts such as TaskbarCreated and WM_POWERBROADCAST.
fn create_window() -> Option<HWND> {
    let class = wide("lidless.tray");
    // SAFETY: class/window creation with valid static data.
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        if RegisterClassExW(&wc) == 0 {
            return None;
        }
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.as_ptr(),
            wide("lidless").as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        (!hwnd.is_null()).then_some(hwnd)
    }
}

fn low_word(v: usize) -> u32 {
    (v & 0xFFFF) as u32
}

fn signed_words(v: usize) -> POINT {
    POINT { x: (v & 0xFFFF) as u16 as i16 as i32, y: ((v >> 16) & 0xFFFF) as u16 as i16 as i32 }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_APP_TRAY => {
            // NOTIFYICON_VERSION_4: event in LOWORD(lParam), anchor point in wParam.
            // Right-click and the keyboard menu key both arrive as WM_CONTEXTMENU.
            if low_word(lparam as usize) == WM_CONTEXTMENU {
                controller::on_context_menu(signed_words(wparam));
            }
            0
        }
        WM_APP_AGENTS => {
            controller::on_agents(wparam);
            0
        }
        WM_TIMER => {
            match wparam {
                controller::TIMER_POLL => controller::on_poll(),
                controller::TIMER_DUE => controller::on_reconcile(),
                _ => {}
            }
            0
        }
        WM_POWERBROADCAST => {
            if wparam == PBT_APMPOWERSTATUSCHANGE as usize {
                controller::on_reconcile();
            }
            1
        }
        WM_ENDSESSION => {
            if wparam != 0 {
                controller::on_end_session();
            }
            0
        }
        WM_DESTROY => {
            // SAFETY: no preconditions.
            unsafe { PostQuitMessage(0) };
            0
        }
        m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed) => {
            controller::on_taskbar_created();
            0
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
