//! Runs agent detection off the UI thread. The first scan can replay ~100 MB of journals
//! (seconds of disk and CPU); doing that on the tray thread froze the menu at login.

use crate::agents::AgentMonitor;
use crate::win::WM_APP_AGENTS;
use std::sync::mpsc::{Sender, channel};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

pub fn encode(result: Option<&'static str>) -> usize {
    match result {
        None => 0,
        Some("Codex") => 1,
        Some("Claude") => 2,
        Some("Codex + Claude") => 3,
        // An unknown label must not read as "Codex + Claude"; report no agent instead.
        Some(_) => 0,
    }
}

pub fn decode(code: usize) -> Option<&'static str> {
    match code {
        1 => Some("Codex"),
        2 => Some("Claude"),
        3 => Some("Codex + Claude"),
        _ => None,
    }
}

pub struct AgentWorker {
    requests: Option<Sender<()>>,
}

impl AgentWorker {
    /// Results arrive as WM_APP_AGENTS posted to `hwnd`.
    pub fn spawn(hwnd: HWND) -> Self {
        let (tx, rx) = channel::<()>();
        let target = hwnd as usize;
        let spawned = std::thread::Builder::new()
            .name("lidless-agents".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                let mut monitor = AgentMonitor::new();
                while rx.recv().is_ok() {
                    // Coalesce requests that queued up during a slow scan.
                    while rx.try_recv().is_ok() {}
                    let code = encode(monitor.detect());
                    // SAFETY: posting to a window handle; an invalid handle just fails.
                    unsafe { PostMessageW(target as HWND, WM_APP_AGENTS, code, 0) };
                }
            });
        Self { requests: spawned.ok().map(|_| tx) }
    }

    /// Ask for a scan; the result is posted back when it finishes.
    pub fn request(&self) {
        if let Some(tx) = &self.requests {
            let _ = tx.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_round_trip() {
        for name in [None, Some("Codex"), Some("Claude"), Some("Codex + Claude")] {
            assert_eq!(decode(encode(name)), name);
        }
    }
}
