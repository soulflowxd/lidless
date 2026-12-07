//! Native right-click menu. Built only when opened and destroyed right after, so nothing
//! is kept or rebuilt in the background.

use crate::app::{Core, ceil_minutes};
use crate::battery::Battery;
use crate::win::wide;
use std::time::SystemTime;
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CheckMenuRadioItem, CreatePopupMenu, DestroyMenu, GetSystemMetrics, HMENU,
    MF_BYCOMMAND, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, PostMessageW,
    SM_MENUDROPALIGNMENT, SetForegroundWindow, SetMenuDefaultItem, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTALIGN, TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_NULL,
};

pub const AGENT_DELAYS: [u32; 7] = [0, 1, 5, 10, 15, 30, 60];
pub const AUTO_OFF: [u32; 6] = [0, 15, 30, 60, 120, 240];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmd {
    KeepAwake,
    AutoAgent,
    AgentDelay(u32),
    AutoOff(u32),
    BatteryGuard,
    ThermalGuard,
    Startup,
    Quit,
}

const ID_TITLE: u32 = 1;
const ID_INFO: u32 = 2;
const ID_KEEP_AWAKE: u32 = 10;
const ID_AUTO_AGENT: u32 = 11;
const ID_BATTERY: u32 = 12;
const ID_THERMAL: u32 = 13;
const ID_STARTUP: u32 = 16;
const ID_QUIT: u32 = 17;
const ID_DELAY_BASE: u32 = 100;
const ID_AUTO_OFF_BASE: u32 = 200;

impl Cmd {
    fn from_id(id: u32) -> Option<Cmd> {
        Some(match id {
            ID_KEEP_AWAKE => Cmd::KeepAwake,
            ID_AUTO_AGENT => Cmd::AutoAgent,
            ID_BATTERY => Cmd::BatteryGuard,
            ID_THERMAL => Cmd::ThermalGuard,
            ID_STARTUP => Cmd::Startup,
            ID_QUIT => Cmd::Quit,
            id if (ID_DELAY_BASE..ID_DELAY_BASE + AGENT_DELAYS.len() as u32).contains(&id) => {
                Cmd::AgentDelay(AGENT_DELAYS[(id - ID_DELAY_BASE) as usize])
            }
            id if (ID_AUTO_OFF_BASE..ID_AUTO_OFF_BASE + AUTO_OFF.len() as u32).contains(&id) => {
                Cmd::AutoOff(AUTO_OFF[(id - ID_AUTO_OFF_BASE) as usize])
            }
            _ => return None,
        })
    }
}

/// Everything the menu shows, captured before the (modal) menu opens.
pub struct View {
    pub core_status: String,
    pub manual: bool,
    pub auto_agent: bool,
    pub agent_line: Option<String>,
    pub agent_delay: u32,
    pub grace_line: Option<String>,
    pub battery_line: String,
    pub auto_off_line: Option<String>,
    pub auto_off: u32,
    pub battery_guard: bool,
    pub battery_cutoff: u32,
    pub thermal_guard: bool,
    pub thermal_cutoff: i32,
    pub thermal_line: Option<String>,
    pub startup: bool,
}

fn plural(m: u32) -> String {
    if m == 1 { "1 minute".into() } else { format!("{m} minutes") }
}

impl View {
    pub fn capture(core: &Core, battery: &Battery, startup: bool, now: SystemTime) -> View {
        let p = &core.prefs;
        let grace_line = match (p.auto_agent_mode, core.active_agent, core.agent_grace_until) {
            (true, None, Some(until)) if until > now => Some(format!(
                "Normal lid in {} min",
                ceil_minutes(until.duration_since(now).unwrap_or_default())
            )),
            _ => None,
        };
        let percent = battery.percent.map_or("Battery: unavailable".to_string(), |p| format!("Battery: {p}%"));
        let battery_line = format!("{percent} · {}", if battery.on_ac { "Charging" } else { "On battery" });
        let auto_off_line = core.deadline.map(|end| {
            let left = end.duration_since(now).unwrap_or_default().as_secs() / 60 + 1;
            format!("Auto-off: {left} min left")
        });
        let thermal_line = p.thermal_guard.then(|| match core.temperature {
            Some(t) => format!("Thermal zone: {t:.0}°C"),
            None => "Temperature sensor unavailable".into(),
        });
        View {
            core_status: core.status(now, battery),
            manual: core.manual,
            auto_agent: p.auto_agent_mode,
            agent_line: p.auto_agent_mode.then(|| match core.active_agent {
                Some(name) => format!("Detected: {name}"),
                None => "No active local agent".into(),
            }),
            agent_delay: p.agent_stop_delay_minutes,
            grace_line,
            battery_line,
            auto_off_line,
            auto_off: p.auto_off_minutes,
            battery_guard: p.battery_guard,
            battery_cutoff: p.battery_cutoff,
            thermal_guard: p.thermal_guard,
            thermal_cutoff: p.thermal_cutoff_c,
            thermal_line,
            startup,
        }
    }
}

struct Menu(HMENU);

impl Menu {
    fn new() -> Self {
        // SAFETY: no preconditions.
        Menu(unsafe { CreatePopupMenu() })
    }
    fn item(&self, id: u32, text: &str, checked: bool, enabled: bool) {
        let mut flags = MF_STRING;
        if checked {
            flags |= MF_CHECKED;
        }
        if !enabled {
            flags |= MF_GRAYED;
        }
        // SAFETY: valid menu and NUL-terminated text.
        unsafe { AppendMenuW(self.0, flags, id as usize, wide(text).as_ptr()) };
    }
    fn info(&self, text: &str) {
        self.item(ID_INFO, text, false, false);
    }
    fn separator(&self) {
        // SAFETY: valid menu.
        unsafe { AppendMenuW(self.0, MF_SEPARATOR, 0, std::ptr::null()) };
    }
    /// Takes ownership of `sub` (destroyed with the parent).
    fn submenu(&self, text: &str, sub: Menu) {
        let handle = sub.0;
        std::mem::forget(sub);
        // SAFETY: valid menus; the parent now owns `handle`.
        unsafe { AppendMenuW(self.0, MF_STRING | MF_POPUP, handle as usize, wide(text).as_ptr()) };
    }
    fn radio(&self, first: u32, last: u32, checked: u32) {
        // SAFETY: valid menu; ids exist.
        unsafe { CheckMenuRadioItem(self.0, first, last, checked, MF_BYCOMMAND) };
    }
}

impl Drop for Menu {
    fn drop(&mut self) {
        // SAFETY: destroys this menu and its submenus.
        unsafe { DestroyMenu(self.0) };
    }
}

fn build(v: &View) -> Menu {
    let m = Menu::new();
    m.item(ID_TITLE, "lidless", false, false);
    // SAFETY: valid menu; bold title.
    unsafe { SetMenuDefaultItem(m.0, ID_TITLE, 0) };
    m.info(&v.core_status);
    m.separator();
    m.item(ID_KEEP_AWAKE, "Keep awake (manual)", v.manual, true);
    m.item(ID_AUTO_AGENT, "Auto agent detection", v.auto_agent, true);
    if let Some(line) = &v.agent_line {
        m.info(line);
    }
    let delays = Menu::new();
    for (i, &minutes) in AGENT_DELAYS.iter().enumerate() {
        let text = if minutes == 0 { "Immediately".into() } else { plural(minutes) };
        delays.item(ID_DELAY_BASE + i as u32, &text, false, true);
    }
    if let Some(i) = AGENT_DELAYS.iter().position(|&x| x == v.agent_delay) {
        delays.radio(ID_DELAY_BASE, ID_DELAY_BASE + AGENT_DELAYS.len() as u32 - 1, ID_DELAY_BASE + i as u32);
    }
    m.submenu("After agent stops", delays);
    if let Some(line) = &v.grace_line {
        m.info(line);
    }
    m.info(&v.battery_line);
    if let Some(line) = &v.auto_off_line {
        m.info(line);
    }
    let timers = Menu::new();
    for (i, &minutes) in AUTO_OFF.iter().enumerate() {
        let text = if minutes == 0 { "No limit".into() } else { plural(minutes) };
        timers.item(ID_AUTO_OFF_BASE + i as u32, &text, false, true);
    }
    if let Some(i) = AUTO_OFF.iter().position(|&x| x == v.auto_off) {
        timers.radio(ID_AUTO_OFF_BASE, ID_AUTO_OFF_BASE + AUTO_OFF.len() as u32 - 1, ID_AUTO_OFF_BASE + i as u32);
    }
    m.submenu("Auto-off timer", timers);
    m.separator();
    m.item(ID_BATTERY, &format!("Battery guard ({}%)", v.battery_cutoff), v.battery_guard, true);
    m.item(ID_THERMAL, &format!("Thermal guard ({}°C)", v.thermal_cutoff), v.thermal_guard, true);
    if let Some(line) = &v.thermal_line {
        m.info(line);
    }
    m.separator();
    m.item(ID_STARTUP, "Launch on startup", v.startup, true);
    m.separator();
    m.item(ID_QUIT, "Quit", false, true);
    m
}

/// Show the menu at `at` and return the chosen command. Runs a modal loop: the caller must
/// not hold any app borrow.
pub fn show(hwnd: HWND, view: &View, at: POINT) -> Option<Cmd> {
    let menu = build(view);
    // SAFETY: valid window/menu. SetForegroundWindow + WM_NULL is the documented pattern
    // so the menu closes when the user clicks elsewhere.
    let id = unsafe {
        SetForegroundWindow(hwnd);
        let align = if GetSystemMetrics(SM_MENUDROPALIGNMENT) != 0 { TPM_RIGHTALIGN } else { TPM_LEFTALIGN };
        let id = TrackPopupMenuEx(
            menu.0,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | align,
            at.x,
            at.y,
            hwnd,
            std::ptr::null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        id
    };
    drop(menu);
    Cmd::from_id(id as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::Preferences;

    #[test]
    fn command_ids_round_trip() {
        assert_eq!(Cmd::from_id(ID_DELAY_BASE + 2), Some(Cmd::AgentDelay(5)));
        assert_eq!(Cmd::from_id(ID_AUTO_OFF_BASE + 5), Some(Cmd::AutoOff(240)));
        assert_eq!(Cmd::from_id(ID_INFO), None);
        assert_eq!(Cmd::from_id(0), None);
    }

    #[test]
    fn view_lines() {
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let mut core = Core::new(Preferences { auto_agent_mode: true, ..Preferences::default() });
        core.set_auto_off(30, now);
        core.thermal_update(None);
        let battery = Battery { percent: Some(57), on_ac: false, on_battery: true };
        let v = View::capture(&core, &battery, false, now);
        assert_eq!(v.battery_line, "Battery: 57% · On battery");
        assert_eq!(v.auto_off_line.as_deref(), Some("Auto-off: 31 min left"));
        assert_eq!(v.agent_line.as_deref(), Some("No active local agent"));
        assert_eq!(v.thermal_line.as_deref(), Some("Temperature sensor unavailable"));
        core.prefs.thermal_guard = false;
        let v = View::capture(&core, &battery, false, now);
        assert_eq!(v.thermal_line, None, "thermal off hides the reading");
    }
}
