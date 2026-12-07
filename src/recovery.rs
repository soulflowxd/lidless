//! Saved lid action (recovery.json), the legacy input-guard marker and the `--watch`
//! watchdog. On-disk formats stay identical to v0.5.x so upgrades mid-session recover:
//! recovery.json = {"Scheme":"<lowercase guid, .NET 'D' format>","Ac":0,"Dc":1}.

use crate::win::{Res, last_error, wide};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
/// How long to wait for another lidless process holding the recovery lock.
const LOCK_TIMEOUT_MS: u32 = 10_000;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateMutexW, CreateProcessW, GetCurrentProcessId, INFINITE, OpenProcess,
    PROCESS_INFORMATION, PROCESS_SYNCHRONIZE, ReleaseMutex, STARTUPINFOW, WaitForSingleObject,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Recovery {
    pub scheme: crate::power::Guid,
    pub ac: u32,
    pub dc: u32,
}

/// Wire shape of the C# `record Recovery(Guid Scheme, uint Ac, uint Dc)` as written by
/// System.Text.Json defaults (PascalCase names, declaration order, compact).
#[derive(serde::Serialize, serde::Deserialize)]
struct RecoveryJson {
    #[serde(rename = "Scheme")]
    scheme: String,
    #[serde(rename = "Ac")]
    ac: u32,
    #[serde(rename = "Dc")]
    dc: u32,
}

fn to_json(state: &Recovery) -> String {
    let wire = RecoveryJson { scheme: state.scheme.to_string(), ac: state.ac, dc: state.dc };
    serde_json::to_string(&wire).expect("plain struct always serializes")
}

fn from_json(text: &str) -> Res<Recovery> {
    // File.ReadAllText in the C# app tolerated a UTF-8 BOM; do the same.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let wire: RecoveryJson =
        serde_json::from_str(text).map_err(|e| format!("recovery.json is not valid: {e}"))?;
    Ok(Recovery { scheme: wire.scheme.parse()?, ac: wire.ac, dc: wire.dc })
}

/// %LOCALAPPDATA%\lidless\recovery.json
pub fn file_path() -> PathBuf {
    crate::win::data_dir().join("recovery.json")
}

/// Write `text` to `path` atomically and durably: `<path>.tmp`, flushed to disk, then
/// renamed over `path`. A lid-closed laptop on battery can lose power at any moment, and
/// an unflushed rename can leave an empty file behind.
pub fn write_durable(path: &std::path::Path, text: &str) -> Res<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let mut tmp = path.to_path_buf().into_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let written = std::fs::File::create(&tmp)
        .and_then(|mut f| f.write_all(text.as_bytes()).and_then(|()| f.sync_all()));
    // std::fs::rename replaces an existing destination on Windows.
    written.and_then(|()| std::fs::rename(&tmp, path)).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

pub fn save(state: &Recovery) -> Res<()> {
    write_durable(&file_path(), &to_json(state))
}

/// None when the file does not exist.
pub fn read() -> Res<Option<Recovery>> {
    match std::fs::read_to_string(file_path()) {
        Ok(text) => from_json(&text).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Owned wait on the named mutex Local\lidless-recovery; released and closed on drop.
struct RecoveryLock(HANDLE);

impl RecoveryLock {
    fn acquire() -> Res<Self> {
        let name = wide("Local\\lidless-recovery");
        // SAFETY: name is a NUL-terminated UTF-16 string that outlives the call.
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(last_error());
        }
        // SAFETY: handle is a valid mutex handle owned by this function.
        let wait = unsafe { WaitForSingleObject(handle, LOCK_TIMEOUT_MS) };
        // An abandoned mutex (holder crashed) is still owned by us now; proceed.
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            Ok(Self(handle))
        } else {
            let err = if wait == WAIT_TIMEOUT {
                "Another lidless process is still restoring the lid action.".to_string()
            } else {
                last_error()
            };
            // SAFETY: handle is valid and not used after this.
            unsafe { CloseHandle(handle) };
            Err(err)
        }
    }
}

impl Drop for RecoveryLock {
    fn drop(&mut self) {
        // SAFETY: self.0 is a mutex handle this thread owns; released and closed once.
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

/// Values to write back: the saved action where lidless left 0 ("do nothing"), and the
/// current one where the user picked something else meanwhile.
fn merge((ac, dc): (u32, u32), saved: &Recovery) -> (u32, u32) {
    (if ac == 0 { saved.ac } else { ac }, if dc == 0 { saved.dc } else { dc })
}

/// Under named mutex Local\lidless-recovery: if a saved state exists, write back
/// `merge(current, saved)` on the saved scheme, activating it only if it is still the
/// active scheme; then delete the file.
pub fn restore() -> Res<()> {
    let _lock = RecoveryLock::acquire()?;
    let Some(saved) = read()? else { return Ok(()) };
    // Restore the saved plan without switching away from a newly selected plan.
    let active = crate::power::active_scheme()? == saved.scheme;
    let (ac, dc) = merge(crate::power::read_lid(&saved.scheme)?, &saved);
    crate::power::write_lid(&saved.scheme, ac, dc, active)?;
    // The lid action is back. If the file can't be deleted (held by a scanner), a later
    // restore re-applies the same merge, which keeps the user's values: harmless.
    let _ = std::fs::remove_file(file_path());
    Ok(())
}

/// Legacy input-guard marker %LOCALAPPDATA%\lidless\input-guard-active. The input guard was
/// removed in v0.6.0, but a v0.5.x app killed while its guard was on leaves this marker;
/// honour that app's promise to lock Windows, once, then clear it.
pub mod guard_marker {
    use windows_sys::Win32::System::Shutdown::LockWorkStation;

    /// If marked, LockWorkStation and clear the marker when the lock request succeeds.
    pub fn lock_if_marked() {
        let path = crate::win::data_dir().join("input-guard-active");
        // SAFETY: LockWorkStation takes no arguments.
        if path.exists() && unsafe { LockWorkStation() } != 0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Exactly one watchdog process per tray process.
#[derive(Default)]
pub struct Watchdog {
    /// Handle of the spawned watchdog process; closed on drop (OwnedHandle's Drop calls
    /// CloseHandle). The watchdog itself is never killed: it must outlive the tray.
    process: Option<OwnedHandle>,
}

impl Watchdog {
    /// Spawn `<this exe> --watch <pid> "<recovery path>"` (no window) the first time it is
    /// called; later calls do nothing while that process is still alive.
    pub fn ensure(&mut self) -> Res<()> {
        if let Some(process) = &self.process {
            // SAFETY: the handle is owned by self and valid; a zero timeout only polls.
            let wait = unsafe { WaitForSingleObject(process.as_raw_handle(), 0) };
            if wait == WAIT_TIMEOUT {
                return Ok(());
            }
        }
        // Exited (or the wait failed): close the old handle before spawning a new one.
        self.process = None;
        self.process = Some(spawn_watchdog()?);
        Ok(())
    }
}

fn spawn_watchdog() -> Res<OwnedHandle> {
    let exe = std::env::current_exe().map_err(|e| format!("Executable path unavailable: {e}"))?;
    // SAFETY: GetCurrentProcessId has no preconditions.
    let pid = unsafe { GetCurrentProcessId() };
    let mut app: Vec<u16> = exe.as_os_str().encode_wide().collect();
    app.push(0);
    let mut cmd: Vec<u16> = Vec::new();
    cmd.push(u16::from(b'"'));
    cmd.extend(exe.as_os_str().encode_wide());
    cmd.extend(OsStr::new(&format!("\" --watch {pid} \"")).encode_wide());
    cmd.extend(file_path().as_os_str().encode_wide());
    cmd.push(u16::from(b'"'));
    cmd.push(0);

    // SAFETY: STARTUPINFOW and PROCESS_INFORMATION are plain C structs; all-zero is valid.
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    // SAFETY: as above.
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: app is NUL-terminated; cmd is a mutable NUL-terminated buffer as
    // CreateProcessW requires; si/pi are valid for the duration of the call.
    let ok = unsafe {
        CreateProcessW(
            app.as_ptr(),
            cmd.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_NO_WINDOW,
            std::ptr::null(),
            std::ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(last_error());
    }
    // SAFETY: on success both handles are valid and owned by us; the thread handle is not
    // needed, and the process handle is transferred into an OwnedHandle exactly once.
    unsafe {
        CloseHandle(pi.hThread);
        Ok(OwnedHandle::from_raw_handle(pi.hProcess))
    }
}

/// Watchdog mode body: wait for `parent` to exit (if it cannot be opened, treat as exited
/// only when it no longer exists), ignore if `file` != file_path(), then
/// guard_marker::lock_if_marked() and restore() (errors ignored: recovery.json stays for
/// the next launch).
pub fn run_watch(parent: u32, file: &OsStr) {
    // Separate process survives a tray crash or force-quit.
    // SAFETY: OpenProcess has no pointer arguments.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, parent) };
    if handle.is_null() {
        // SAFETY: read immediately after the failing call.
        if unsafe { GetLastError() } != ERROR_INVALID_PARAMETER {
            return; // Exists but inaccessible (or other failure): do nothing, like C#.
        }
    } else {
        // SAFETY: handle is a valid process handle owned here and closed exactly once.
        unsafe {
            WaitForSingleObject(handle, INFINITE);
            CloseHandle(handle);
        }
    }
    if file_path().as_os_str() != file {
        return;
    }
    guard_marker::lock_if_marked();
    let _ = restore();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_csharp_json_with_uppercase_guid() {
        let r = from_json(r#"{"Scheme":"381B4222-F694-41F0-9685-FF5BB260DF2E","Ac":1,"Dc":2}"#)
            .unwrap();
        assert_eq!(r.scheme, "381b4222-f694-41f0-9685-ff5bb260df2e".parse().unwrap());
        assert_eq!((r.ac, r.dc), (1, 2));
    }

    #[test]
    fn parses_with_bom() {
        let r = from_json("\u{feff}{\"Scheme\":\"381b4222-f694-41f0-9685-ff5bb260df2e\",\"Ac\":0,\"Dc\":0}")
            .unwrap();
        assert_eq!((r.ac, r.dc), (0, 0));
    }

    #[test]
    fn serializes_like_system_text_json() {
        let r = Recovery {
            scheme: "381B4222-F694-41F0-9685-FF5BB260DF2E".parse().unwrap(),
            ac: 1,
            dc: 2,
        };
        assert_eq!(
            to_json(&r),
            r#"{"Scheme":"381b4222-f694-41f0-9685-ff5bb260df2e","Ac":1,"Dc":2}"#
        );
        assert_eq!(from_json(&to_json(&r)).unwrap(), r);
    }

    #[test]
    fn merge_restores_only_what_lidless_zeroed() {
        let saved = Recovery { scheme: "381b4222-f694-41f0-9685-ff5bb260df2e".parse().unwrap(), ac: 1, dc: 2 };
        assert_eq!(merge((0, 0), &saved), (1, 2));
        assert_eq!(merge((3, 0), &saved), (3, 2));
        assert_eq!(merge((0, 3), &saved), (1, 3));
    }

    #[test]
    fn write_durable_replaces_existing_file() {
        let dir = std::env::temp_dir().join(format!("lidless-test-{}", std::process::id()));
        let path = dir.join("x.json");
        write_durable(&path, "one").unwrap();
        write_durable(&path, "two").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        assert!(!dir.join("x.json.tmp").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_malformed_json() {
        assert!(from_json("").is_err());
        assert!(from_json(r#"{"Scheme":"nope","Ac":1,"Dc":2}"#).is_err());
        assert!(from_json(r#"{"Scheme":"381b4222-f694-41f0-9685-ff5bb260df2e","Ac":-1,"Dc":2}"#).is_err());
    }

    #[test]
    fn run_watch_ignores_foreign_file_for_dead_parent() {
        // Nonexistent PID -> treated as exited; mismatched file -> returns before any
        // lock or restore, so this never touches power settings or the workstation.
        run_watch(0xFFFF_FFF0, OsStr::new("C:\\not-lidless\\recovery.json"));
    }

    #[test]
    fn recovery_lock_acquires_and_releases() {
        // Exercises the create/wait/release path of the named mutex; touches no files.
        drop(RecoveryLock::acquire().unwrap());
        drop(RecoveryLock::acquire().unwrap());
    }
}
