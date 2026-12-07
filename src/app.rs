//! Port of TrayApp's state and decisions. `Core` is pure (no Win32 calls) and unit-tested;
//! `App` applies its decisions to Windows.

use crate::battery::Battery;
use crate::prefs::Preferences;
use std::time::{Duration, SystemTime};

const POWER_RETRY: Duration = Duration::from_secs(60);

pub fn minutes(m: u32) -> Duration {
    Duration::from_secs(u64::from(m) * 60)
}

/// What reconcile wants done to the lid setting.
#[derive(Debug, PartialEq, Eq)]
pub enum PowerAction {
    Enable { show_error: bool },
    Disable,
    Nothing,
}

#[derive(Debug, Default)]
pub struct Core {
    pub prefs: Preferences,
    /// Lid action changed and sleep inhibited.
    pub enabled: bool,
    /// Manual "Keep awake" request (independent of agent detection).
    pub manual: bool,
    /// Auto-off deadline; it only ends the manual request.
    pub deadline: Option<SystemTime>,
    pub active_agent: Option<&'static str>,
    pub agent_grace_until: Option<SystemTime>,
    pub temperature: Option<f32>,
    pub too_hot: bool,
    pub power_error: Option<String>,
    pub last_power_attempt: Option<SystemTime>,
}

impl Core {
    pub fn new(prefs: Preferences) -> Self {
        Self { prefs, ..Self::default() }
    }

    fn grace_active(&self, now: SystemTime) -> bool {
        self.agent_grace_until.is_some_and(|until| until > now)
    }

    pub fn agent_keeping_awake(&self, now: SystemTime) -> bool {
        self.prefs.auto_agent_mode && (self.active_agent.is_some() || self.grace_active(now))
    }

    pub fn wanted(&self, now: SystemTime) -> bool {
        self.manual || self.agent_keeping_awake(now)
    }

    pub fn battery_low(&self, battery: &Battery) -> bool {
        battery.on_battery && battery.percent.is_some_and(|p| u32::from(p) <= self.prefs.battery_cutoff)
    }

    /// Battery and thermal guards take priority over manual and agent requests.
    pub fn guarded(&self, battery: &Battery) -> bool {
        self.prefs.battery_guard && self.battery_low(battery) || self.prefs.thermal_guard && self.too_hot
    }

    /// Port of ReconcilePower's decision.
    pub fn decide(&mut self, now: SystemTime, battery: &Battery, show_error: bool) -> PowerAction {
        let wanted = self.wanted(now);
        let guarded = self.guarded(battery);
        if !wanted {
            self.power_error = None;
        }
        let may_retry = show_error
            || self.power_error.is_none()
            || self
                .last_power_attempt
                .is_none_or(|t| now.duration_since(t).unwrap_or_default() > POWER_RETRY);
        if wanted && !guarded && !self.enabled && may_retry {
            PowerAction::Enable { show_error }
        } else if (!wanted || guarded) && self.enabled {
            PowerAction::Disable
        } else {
            PowerAction::Nothing
        }
    }

    /// Port of Toggle(): flip the manual request; the timer restarts with it.
    pub fn toggle_manual(&mut self, now: SystemTime) {
        self.manual = !self.manual;
        self.deadline = (self.manual && self.prefs.auto_off_minutes > 0)
            .then(|| now + minutes(self.prefs.auto_off_minutes));
    }

    /// Picking a timer length turns the manual request on (as in the C# app).
    pub fn set_auto_off(&mut self, m: u32, now: SystemTime) {
        self.prefs.auto_off_minutes = m;
        if m > 0 {
            self.manual = true;
        }
        self.deadline = (self.manual && m > 0).then(|| now + minutes(m));
    }

    pub fn set_agent_delay(&mut self, m: u32, now: SystemTime) {
        self.prefs.agent_stop_delay_minutes = m;
        if self.agent_grace_until.is_some() {
            self.agent_grace_until = Some(now + minutes(m));
        }
    }

    pub fn set_auto_agent(&mut self, on: bool) {
        self.prefs.auto_agent_mode = on;
        if !on {
            self.active_agent = None;
            self.agent_grace_until = None;
        }
    }

    /// Port of ReconcileAuto's state update after a detection.
    pub fn agent_update(&mut self, detected: Option<&'static str>, now: SystemTime) {
        let previous = self.active_agent;
        self.active_agent = detected;
        if detected.is_some() {
            self.agent_grace_until = None;
        } else if previous.is_some() && self.prefs.agent_stop_delay_minutes > 0 {
            self.agent_grace_until = Some(now + minutes(self.prefs.agent_stop_delay_minutes));
        }
    }

    /// Port of PollThermal's hysteresis: pause at the cutoff, resume 10 °C below it.
    pub fn thermal_update(&mut self, temperature: Option<f32>) {
        self.temperature = temperature;
        match temperature {
            Some(t) if t >= self.prefs.thermal_cutoff_c as f32 => self.too_hot = true,
            Some(t) if t <= (self.prefs.thermal_cutoff_c - 10) as f32 => self.too_hot = false,
            Some(_) => {}
            None => self.too_hot = false,
        }
    }

    /// Ends an expired auto-off timer (manual request only) and an expired agent delay.
    /// Returns true when something changed.
    pub fn expire(&mut self, now: SystemTime) -> bool {
        let mut changed = false;
        if self.deadline.is_some_and(|d| d <= now) {
            self.manual = false;
            self.deadline = None;
            changed = true;
        }
        if self.agent_grace_until.is_some_and(|g| g <= now) {
            self.agent_grace_until = None;
            changed = true;
        }
        changed
    }

    /// Earliest pending deadline, for the one-shot timer.
    pub fn next_due(&self) -> Option<SystemTime> {
        match (self.deadline, self.agent_grace_until) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Menu status line (same strings as the C# app).
    pub fn status(&self, now: SystemTime, battery: &Battery) -> String {
        if self.enabled {
            let agent = self.agent_keeping_awake(now);
            return match (self.manual, agent, self.active_agent) {
                (true, true, _) => "Active · manual + agent".into(),
                (true, false, _) => "Active · manual".into(),
                (false, _, Some(name)) => format!("Active · {name}"),
                (false, _, None) => "Active · agent delay".into(),
            };
        }
        if self.power_error.is_some() {
            "Power setting unavailable".into()
        } else if self.prefs.thermal_guard && self.too_hot {
            "Paused · high temperature".into()
        } else if self.prefs.battery_guard && self.battery_low(battery) {
            "Paused · low battery".into()
        } else {
            "Normal lid behavior".into()
        }
    }
}

/// Whole minutes, rounded up (C# Math.Ceiling on TotalMinutes).
pub fn ceil_minutes(d: Duration) -> u64 {
    d.as_secs().div_ceil(60)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AC: Battery = Battery { percent: Some(80), on_ac: true, on_battery: false };
    const LOW: Battery = Battery { percent: Some(15), on_ac: false, on_battery: true };

    fn t0() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000)
    }

    #[test]
    fn manual_request_enables_and_disables() {
        let mut c = Core::new(Preferences::default());
        c.toggle_manual(t0());
        assert_eq!(c.decide(t0(), &AC, true), PowerAction::Enable { show_error: true });
        c.enabled = true;
        c.toggle_manual(t0());
        assert_eq!(c.decide(t0(), &AC, false), PowerAction::Disable);
    }

    #[test]
    fn battery_guard_pauses_both_requests() {
        let mut c = Core::new(Preferences { auto_agent_mode: true, ..Preferences::default() });
        c.manual = true;
        c.agent_update(Some("Claude"), t0());
        c.enabled = true;
        assert_eq!(c.decide(t0(), &LOW, false), PowerAction::Disable);
        c.enabled = false;
        assert_eq!(c.decide(t0(), &LOW, false), PowerAction::Nothing);
        assert_eq!(c.status(t0(), &LOW), "Paused · low battery");
        c.prefs.battery_guard = false;
        assert!(matches!(c.decide(t0(), &LOW, false), PowerAction::Enable { .. }));
    }

    #[test]
    fn thermal_guard_has_hysteresis_and_priority() {
        let mut c = Core::new(Preferences::default());
        c.manual = true;
        c.enabled = true;
        c.thermal_update(Some(91.0));
        assert!(c.too_hot);
        assert_eq!(c.decide(t0(), &AC, false), PowerAction::Disable);
        c.thermal_update(Some(85.0));
        assert!(c.too_hot, "stays paused until 80 °C");
        c.thermal_update(Some(80.0));
        assert!(!c.too_hot);
        c.thermal_update(None);
        assert!(!c.too_hot, "no reading never claims a temperature");
    }

    #[test]
    fn timer_only_ends_manual_request() {
        let mut c = Core::new(Preferences { auto_agent_mode: true, ..Preferences::default() });
        c.set_auto_off(15, t0());
        assert!(c.manual);
        c.agent_update(Some("Codex"), t0());
        let later = t0() + minutes(16);
        assert!(c.expire(later));
        assert!(!c.manual);
        assert!(c.wanted(later), "agent request is independent of the timer");
    }

    #[test]
    fn agent_stop_starts_grace_then_expires() {
        let mut c = Core::new(Preferences { auto_agent_mode: true, ..Preferences::default() });
        c.agent_update(Some("Claude"), t0());
        c.agent_update(None, t0());
        assert_eq!(c.agent_grace_until, Some(t0() + minutes(5)));
        assert!(c.wanted(t0() + minutes(4)));
        c.agent_update(Some("Claude"), t0() + minutes(1));
        assert_eq!(c.agent_grace_until, None, "new turn cancels the countdown");
        c.agent_update(None, t0() + minutes(2));
        assert!(c.expire(t0() + minutes(8)));
        assert!(!c.wanted(t0() + minutes(8)));
    }

    #[test]
    fn immediate_agent_delay_has_no_grace() {
        let mut c = Core::new(Preferences { auto_agent_mode: true, agent_stop_delay_minutes: 0, ..Preferences::default() });
        c.agent_update(Some("Codex"), t0());
        c.agent_update(None, t0());
        assert_eq!(c.agent_grace_until, None);
    }

    #[test]
    fn power_error_retries_after_a_minute() {
        let mut c = Core::new(Preferences::default());
        c.manual = true;
        c.power_error = Some("denied".into());
        c.last_power_attempt = Some(t0());
        assert_eq!(c.decide(t0() + Duration::from_secs(30), &AC, false), PowerAction::Nothing);
        assert!(matches!(c.decide(t0() + Duration::from_secs(61), &AC, false), PowerAction::Enable { .. }));
        assert!(matches!(c.decide(t0(), &AC, true), PowerAction::Enable { .. }), "user action always retries");
    }

    #[test]
    fn status_strings() {
        let mut c = Core::new(Preferences { auto_agent_mode: true, ..Preferences::default() });
        assert_eq!(c.status(t0(), &AC), "Normal lid behavior");
        c.enabled = true;
        c.agent_update(Some("Codex + Claude"), t0());
        assert_eq!(c.status(t0(), &AC), "Active · Codex + Claude");
        c.manual = true;
        assert_eq!(c.status(t0(), &AC), "Active · manual + agent");
        c.manual = false;
        c.agent_update(None, t0());
        assert_eq!(c.status(t0(), &AC), "Active · agent delay");
    }

    #[test]
    fn next_due_is_earliest() {
        let mut c = Core::new(Preferences::default());
        assert_eq!(c.next_due(), None);
        c.deadline = Some(t0() + minutes(10));
        c.agent_grace_until = Some(t0() + minutes(3));
        assert_eq!(c.next_due(), Some(t0() + minutes(3)));
    }

    #[test]
    fn ceil_minutes_rounds_up() {
        assert_eq!(ceil_minutes(Duration::from_secs(61)), 2);
        assert_eq!(ceil_minutes(Duration::from_secs(60)), 1);
    }
}
