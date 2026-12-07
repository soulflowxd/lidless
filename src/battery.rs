//! GetSystemPowerStatus wrapper.

use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
    /// 0..=100, None when unknown (BatteryLifePercent == 255).
    pub percent: Option<u8>,
    /// ACLineStatus == 1.
    pub on_ac: bool,
    /// ACLineStatus == 0 (unknown counts as neither).
    pub on_battery: bool,
}

fn from_status(s: &SYSTEM_POWER_STATUS) -> Battery {
    Battery {
        // 255 means unknown; anything else above 100 is out of contract, so treat it the same.
        percent: (s.BatteryLifePercent <= 100).then_some(s.BatteryLifePercent),
        on_ac: s.ACLineStatus == 1,
        on_battery: s.ACLineStatus == 0,
    }
}

pub fn status() -> Battery {
    // SAFETY: SYSTEM_POWER_STATUS is a plain C struct; all-zero is valid.
    let mut s: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: s is a valid out-pointer for the duration of the call.
    if unsafe { GetSystemPowerStatus(&mut s) } == 0 {
        return Battery { percent: None, on_ac: false, on_battery: false };
    }
    from_status(&s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(line: u8, percent: u8) -> SYSTEM_POWER_STATUS {
        SYSTEM_POWER_STATUS {
            ACLineStatus: line,
            BatteryFlag: 0,
            BatteryLifePercent: percent,
            SystemStatusFlag: 0,
            BatteryLifeTime: 0,
            BatteryFullLifeTime: 0,
        }
    }

    #[test]
    fn maps_fields() {
        assert_eq!(
            from_status(&raw(1, 80)),
            Battery { percent: Some(80), on_ac: true, on_battery: false }
        );
        assert_eq!(
            from_status(&raw(0, 0)),
            Battery { percent: Some(0), on_ac: false, on_battery: true }
        );
        assert_eq!(
            from_status(&raw(255, 255)),
            Battery { percent: None, on_ac: false, on_battery: false }
        );
    }

    #[test]
    fn live_status_is_in_range() {
        let b = status();
        assert!(b.percent.is_none_or(|p| p <= 100));
        assert!(!(b.on_ac && b.on_battery));
    }
}
