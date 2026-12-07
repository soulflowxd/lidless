//! Applies `Core` decisions to Windows and owns every OS resource. The app lives in a
//! thread-local RefCell; modal UI (the menu and message boxes) always runs *without* a
//! borrow held, so window messages arriving during those loops can't re-enter it.

use crate::agent_worker::{self, AgentWorker};
use crate::app::{Core, PowerAction};
use crate::menu::{Cmd, View};
use crate::prefs::Preferences;
use crate::recovery::{self, Recovery, Watchdog};
use crate::thermal::Thermal;
use crate::tray::Tray;
use crate::{battery, power, startup, win};
use std::cell::{Cell, RefCell};
use std::time::SystemTime;
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, KillTimer, MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MESSAGEBOX_STYLE,
    MessageBoxW, SetTimer,
};

pub const TIMER_POLL: usize = 1;
pub const TIMER_DUE: usize = 2;
const POLL_MS: u32 = 15_000;

pub struct App {
    hwnd: HWND,
    core: Core,
    tray: Tray,
    agents: AgentWorker,
    thermal: Thermal,
    watchdog: Watchdog,
    /// Errors raised while borrowed; shown afterwards by `flush_errors`.
    errors: Vec<String>,
    /// Last error queued, so a failure that repeats every poll is shown once.
    last_error: Option<String>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    /// Set once the session ends: nothing may change the lid action after that.
    static ENDING: Cell<bool> = const { Cell::new(false) };
    /// An error box is open; its modal loop must not stack another one on top.
    static SHOWING: Cell<bool> = const { Cell::new(false) };
}

/// Run `f` on the app if it exists and is not already borrowed (re-entrant messages are
/// dropped; the next timer tick catches up).
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    if ENDING.get() {
        return None;
    }
    APP.with(|cell| cell.try_borrow_mut().ok().and_then(|mut slot| slot.as_mut().map(f)))
}

pub fn message_box(text: &str, title: &str, style: MESSAGEBOX_STYLE) {
    // SAFETY: NUL-terminated strings; no owner so the box works while the tray is hidden.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            win::wide(text).as_ptr(),
            win::wide(title).as_ptr(),
            style | MB_OK | MB_TOPMOST | MB_SETFOREGROUND,
        )
    };
}

/// Show queued errors, one box at a time (errors raised meanwhile wait for the next call).
fn flush_errors() {
    if SHOWING.get() {
        return;
    }
    let errors = with_app(|app| std::mem::take(&mut app.errors)).unwrap_or_default();
    SHOWING.set(true);
    for text in errors {
        message_box(&text, "lidless", MB_ICONERROR);
    }
    SHOWING.set(false);
}

impl App {
    /// Queue an error unless it repeats the last one.
    fn report(&mut self, text: String) {
        if self.last_error.as_deref() != Some(text.as_str()) {
            self.errors.push(text.clone());
            self.last_error = Some(text);
        }
    }

    fn save_prefs(&mut self) {
        if let Err(e) = self.core.prefs.save() {
            self.report(format!("Could not save settings: {e}"));
        }
    }

    /// The sensor is only read while the thermal guard is on.
    fn poll_thermal(&mut self) {
        if self.core.prefs.thermal_guard {
            let reading = self.thermal.read_celsius();
            self.core.thermal_update(reading);
        } else {
            self.thermal.close();
            self.core.thermal_update(None);
        }
    }

    /// Results come back through on_agents.
    fn poll_agents(&self) {
        if self.core.prefs.auto_agent_mode {
            self.agents.request();
        }
    }

    /// Port of ReconcilePower plus the follow-up bookkeeping (tooltip, one-shot timer).
    fn reconcile(&mut self, show_error: bool) {
        let now = SystemTime::now();
        self.core.expire(now);
        match self.core.decide(now, &battery::status(), show_error) {
            PowerAction::Enable { show_error } => self.enable(show_error),
            PowerAction::Disable => self.disable(),
            PowerAction::Nothing => {}
        }
        self.tray.set_tip(if self.core.enabled { "lidless — active" } else { "lidless — normal lid behavior" });
        self.schedule_due(now);
    }

    fn schedule_due(&self, now: SystemTime) {
        // SAFETY: our own window and timer id.
        unsafe {
            match self.core.next_due() {
                Some(due) => {
                    let ms = due.duration_since(now).unwrap_or_default().as_millis().clamp(250, u32::MAX as u128);
                    SetTimer(self.hwnd, TIMER_DUE, ms as u32, None);
                }
                None => {
                    KillTimer(self.hwnd, TIMER_DUE);
                }
            }
        }
    }

    fn try_enable(&mut self) -> win::Res<()> {
        // A leftover record means an earlier restore failed and the lid may still read 0.
        // Put it back first; saving over it would lose the user's original setting.
        recovery::restore()?;
        let scheme = power::active_scheme()?;
        let (ac, dc) = power::read_lid(&scheme)?;
        recovery::save(&Recovery { scheme, ac, dc })?;
        power::write_lid(&scheme, 0, 0, true).and_then(|()| power::inhibit_sleep(true))?;
        self.core.enabled = true;
        self.core.power_error = None;
        // One watchdog per tray process restores the lid action if this process dies.
        self.watchdog.ensure()
    }

    fn enable(&mut self, show_error: bool) {
        self.core.last_power_attempt = Some(SystemTime::now());
        if let Err(e) = self.try_enable() {
            let _ = power::inhibit_sleep(false);
            let _ = recovery::restore();
            self.core.enabled = false;
            if show_error {
                self.report(format!("Could not change the lid action: {e}"));
            }
            self.core.power_error = Some(e);
        } else {
            self.last_error = None;
        }
    }

    fn disable(&mut self) {
        // Sleep is allowed again even if the lid action can't be put back yet.
        let _ = power::inhibit_sleep(false);
        if let Err(e) = recovery::restore() {
            // Stay enabled so the next poll retries; the error is shown once.
            self.report(format!("Could not restore the lid action: {e}"));
            return;
        }
        self.core.enabled = false;
        self.last_error = None;
    }

    /// Respawn the watchdog if it died (e.g. ended in Task Manager) while active.
    fn check_watchdog(&mut self) {
        if self.core.enabled
            && let Err(e) = self.watchdog.ensure()
        {
            self.report(format!("Could not start the lidless watchdog: {e}"));
        }
    }

    fn view(&self) -> View {
        View::capture(&self.core, &battery::status(), startup::is_enabled(), SystemTime::now())
    }

    fn shutdown(&mut self) {
        if self.core.enabled {
            self.disable();
        } else {
            // A failed enable can leave a record behind with enabled == false.
            let _ = recovery::restore();
        }
        // SAFETY: our own timers.
        unsafe {
            KillTimer(self.hwnd, TIMER_POLL);
            KillTimer(self.hwnd, TIMER_DUE);
        }
    }
}

/// Create the app for `hwnd` (startup restore has already run).
pub fn init(hwnd: HWND) {
    let app = App {
        hwnd,
        core: Core::new(Preferences::load()),
        tray: Tray::new(hwnd),
        agents: AgentWorker::spawn(hwnd),
        thermal: Thermal::new(),
        watchdog: Watchdog::default(),
        errors: Vec::new(),
        last_error: None,
    };
    APP.with(|cell| *cell.borrow_mut() = Some(app));
    with_app(|app| {
        app.poll_thermal();
        app.poll_agents();
        app.reconcile(false);
        // SAFETY: our own window.
        unsafe { SetTimer(hwnd, TIMER_POLL, POLL_MS, None) };
    });
    flush_errors();
}

pub fn on_poll() {
    with_app(|app| {
        app.poll_agents();
        app.poll_thermal();
        app.reconcile(false);
        app.check_watchdog();
    });
    flush_errors();
}

/// One-shot timer (auto-off or agent delay) and battery/AC changes.
pub fn on_reconcile() {
    with_app(|app| app.reconcile(false));
    flush_errors();
}

/// Port of ReconcileAuto, with the scan done on the worker thread.
pub fn on_agents(code: usize) {
    with_app(|app| {
        // Ignore a late result after detection was turned off.
        if app.core.prefs.auto_agent_mode {
            app.core.agent_update(agent_worker::decode(code), SystemTime::now());
            app.reconcile(false);
        }
    });
    flush_errors();
}

pub fn on_taskbar_created() {
    with_app(|app| app.tray.add());
}

pub fn on_context_menu(at: POINT) {
    let Some((hwnd, view)) = with_app(|app| (app.hwnd, app.view())) else { return };
    if let Some(cmd) = crate::menu::show(hwnd, &view, at) {
        run(cmd);
    }
    flush_errors();
}

/// Session ending: restore the lid action like Quit, then stop for good. Nothing may
/// re-enable afterwards (a late agent result, a power event), and no message box is shown.
pub fn on_end_session() {
    let hwnd = with_app(|app| {
        app.shutdown();
        app.errors.clear();
        (!app.core.enabled).then_some(app.hwnd)
    });
    ENDING.set(true);
    let Some(Some(hwnd)) = hwnd else {
        // The app was busy (re-entrant message) or the restore failed: try directly.
        let _ = power::inhibit_sleep(false);
        let _ = recovery::restore();
        return;
    };
    APP.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            *slot = None; // removes the tray icon, stops the agent thread
        }
    });
    // SAFETY: our own window; WM_DESTROY posts the quit message.
    unsafe { DestroyWindow(hwnd) };
}

fn run(cmd: Cmd) {
    let now = SystemTime::now();
    if cmd == Cmd::Quit {
        return quit();
    }
    if cmd == Cmd::Startup {
        if let Err(e) = startup::toggle() {
            message_box(&e, "lidless", MB_ICONERROR);
        }
        return;
    }
    with_app(|app| {
        let mut show_error = false;
        match cmd {
            Cmd::KeepAwake => {
                app.core.toggle_manual(now);
                show_error = true;
            }
            Cmd::AutoAgent => {
                let on = !app.core.prefs.auto_agent_mode;
                app.core.set_auto_agent(on);
                app.save_prefs();
                app.poll_agents();
            }
            Cmd::AgentDelay(m) => {
                app.core.set_agent_delay(m, now);
                app.save_prefs();
            }
            Cmd::AutoOff(m) => {
                app.core.set_auto_off(m, now);
                app.save_prefs();
                show_error = true;
            }
            Cmd::BatteryGuard => {
                app.core.prefs.battery_guard = !app.core.prefs.battery_guard;
                app.save_prefs();
            }
            Cmd::ThermalGuard => {
                app.core.prefs.thermal_guard = !app.core.prefs.thermal_guard;
                app.save_prefs();
                app.poll_thermal();
            }
            Cmd::Startup | Cmd::Quit => {}
        }
        app.reconcile(show_error);
    });
}

fn quit() {
    let hwnd = with_app(|app| {
        app.shutdown();
        app.hwnd
    });
    flush_errors();
    APP.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            *slot = None; // removes the tray icon and closes handles
        }
    });
    if let Some(hwnd) = hwnd {
        // SAFETY: our own window; WM_DESTROY posts the quit message.
        unsafe { DestroyWindow(hwnd) };
    }
}
