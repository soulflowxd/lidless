//! Port of PowerPolicy.cs + SleepInhibitor.cs.
//! Power buttons and lid (4f971e89-eebd-4455-a8de-9e59040e7347) >
//! Lid close action (5ca83367-6e45-459f-a27b-476b1d01c936); 0 = do nothing.

use crate::win::{Res, error_message, last_error};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::System::Power::{
    ES_CONTINUOUS, ES_SYSTEM_REQUIRED, PowerGetActiveScheme, PowerReadACValueIndex,
    PowerReadDCValueIndex, PowerSetActiveScheme, PowerWriteACValueIndex, PowerWriteDCValueIndex,
    SetThreadExecutionState,
};
use windows_sys::core::GUID;

/// Comparable GUID. Display/FromStr use the .NET "D" format, lowercase on output
/// (e.g. 381b4222-f694-41f0-9685-ff5bb260df2e); parsing is case-insensitive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

impl From<GUID> for Guid {
    fn from(g: GUID) -> Self {
        Self { data1: g.data1, data2: g.data2, data3: g.data3, data4: g.data4 }
    }
}

impl From<Guid> for GUID {
    fn from(g: Guid) -> Self {
        GUID { data1: g.data1, data2: g.data2, data3: g.data3, data4: g.data4 }
    }
}

impl std::fmt::Display for Guid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let d = &self.data4;
        write!(
            f,
            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            self.data1, self.data2, self.data3, d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]
        )
    }
}

impl std::str::FromStr for Guid {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let bad = || format!("Invalid GUID: {s}");
        let t = s.trim();
        let t = match t.strip_prefix('{') {
            Some(inner) => inner.strip_suffix('}').ok_or_else(bad)?,
            None => t,
        };
        let b = t.as_bytes();
        if b.len() != 36 {
            return Err(bad());
        }
        for (i, &c) in b.iter().enumerate() {
            let ok = if matches!(i, 8 | 13 | 18 | 23) { c == b'-' } else { c.is_ascii_hexdigit() };
            if !ok {
                return Err(bad());
            }
        }
        // All characters are validated ASCII, so slicing by byte index is safe.
        let hex = |range: std::ops::Range<usize>| u64::from_str_radix(&t[range], 16).map_err(|_| bad());
        let mut data4 = [0u8; 8];
        data4[0] = hex(19..21)? as u8;
        data4[1] = hex(21..23)? as u8;
        for (i, byte) in data4[2..].iter_mut().enumerate() {
            let start = 24 + i * 2;
            *byte = hex(start..start + 2)? as u8;
        }
        Ok(Guid {
            data1: hex(0..8)? as u32,
            data2: hex(9..13)? as u16,
            data3: hex(14..18)? as u16,
            data4,
        })
    }
}

/// GUID_SYSTEM_BUTTON_SUBGROUP (Power buttons and lid).
const BUTTONS: GUID = GUID {
    data1: 0x4f971e89,
    data2: 0xeebd,
    data3: 0x4455,
    data4: [0xa8, 0xde, 0x9e, 0x59, 0x04, 0x0e, 0x73, 0x47],
};

/// GUID_LIDCLOSE_ACTION (Lid close action).
const LID_ACTION: GUID = GUID {
    data1: 0x5ca83367,
    data2: 0x6e45,
    data3: 0x459f,
    data4: [0xa2, 0x7b, 0x47, 0x6b, 0x1d, 0x01, 0xc9, 0x36],
};

fn check(code: u32) -> Res<()> {
    if code == 0 { Ok(()) } else { Err(error_message(code)) }
}

/// PowerGetActiveScheme (free the returned pointer with LocalFree).
pub fn active_scheme() -> Res<Guid> {
    let mut ptr: *mut GUID = std::ptr::null_mut();
    // SAFETY: ptr is a valid out-pointer; a null root key means the default user key.
    check(unsafe { PowerGetActiveScheme(std::ptr::null_mut(), &mut ptr) })?;
    if ptr.is_null() {
        return Err("Windows returned no active power plan.".to_string());
    }
    // SAFETY: on success ptr points to a GUID allocated with LocalAlloc; read it once,
    // then free it exactly once.
    let guid = unsafe {
        let g = std::ptr::read_unaligned(ptr);
        LocalFree(ptr.cast());
        g
    };
    Ok(guid.into())
}

/// (AC, DC) lid-close action indexes for `scheme`.
pub fn read_lid(scheme: &Guid) -> Res<(u32, u32)> {
    let scheme: GUID = (*scheme).into();
    let (mut ac, mut dc) = (0u32, 0u32);
    // SAFETY: all GUID pointers reference live locals/constants; ac/dc are valid out-pointers.
    check(unsafe {
        PowerReadACValueIndex(std::ptr::null_mut(), &scheme, &BUTTONS, &LID_ACTION, &mut ac)
    })?;
    // SAFETY: as above.
    check(unsafe {
        PowerReadDCValueIndex(std::ptr::null_mut(), &scheme, &BUTTONS, &LID_ACTION, &mut dc)
    })?;
    Ok((ac, dc))
}

/// Write AC and DC lid-close actions; when `activate`, PowerSetActiveScheme(scheme)
/// so the change takes effect.
pub fn write_lid(scheme: &Guid, ac: u32, dc: u32, activate: bool) -> Res<()> {
    let scheme: GUID = (*scheme).into();
    // SAFETY: all GUID pointers reference live locals/constants.
    check(unsafe {
        PowerWriteACValueIndex(std::ptr::null_mut(), &scheme, &BUTTONS, &LID_ACTION, ac)
    })?;
    // SAFETY: as above.
    check(unsafe {
        PowerWriteDCValueIndex(std::ptr::null_mut(), &scheme, &BUTTONS, &LID_ACTION, dc)
    })?;
    if activate {
        // SAFETY: scheme is a live local GUID.
        check(unsafe { PowerSetActiveScheme(std::ptr::null_mut(), &scheme) })?;
    }
    Ok(())
}

/// on: SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) (display may still
/// turn off); error if it returns 0. off: SetThreadExecutionState(ES_CONTINUOUS).
pub fn inhibit_sleep(on: bool) -> Res<()> {
    if on {
        // SAFETY: SetThreadExecutionState has no pointer arguments.
        if unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) } == 0 {
            return Err(last_error());
        }
    } else {
        // SAFETY: as above.
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BALANCED: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";

    #[test]
    fn guid_round_trip() {
        let g: Guid = BALANCED.parse().unwrap();
        assert_eq!(g.data1, 0x381b4222);
        assert_eq!(g.data2, 0xf694);
        assert_eq!(g.data3, 0x41f0);
        assert_eq!(g.data4, [0x96, 0x85, 0xff, 0x5b, 0xb2, 0x60, 0xdf, 0x2e]);
        assert_eq!(g.to_string(), BALANCED);
        assert_eq!(Guid::from(GUID::from(g)), g);
    }

    #[test]
    fn guid_parse_uppercase_and_braces() {
        let expected: Guid = BALANCED.parse().unwrap();
        assert_eq!("381B4222-F694-41F0-9685-FF5BB260DF2E".parse::<Guid>().unwrap(), expected);
        assert_eq!("{381B4222-F694-41F0-9685-FF5BB260DF2E}".parse::<Guid>().unwrap(), expected);
        assert_eq!(" {381b4222-f694-41f0-9685-ff5bb260df2e} ".parse::<Guid>().unwrap(), expected);
    }

    #[test]
    fn guid_rejects_bad_input() {
        for s in [
            "",
            "381b4222f69441f09685ff5bb260df2e",
            "{381b4222-f694-41f0-9685-ff5bb260df2e",
            "381b4222-f694-41f0-9685-ff5bb260df2g",
            "381b4222-f694-41f0-9685+ff5bb260df2e",
            "+81b4222-f694-41f0-9685-ff5bb260df2e",
        ] {
            assert!(s.parse::<Guid>().is_err(), "{s:?} should not parse");
        }
    }

    #[test]
    fn constants_match_documented_guids() {
        assert_eq!(Guid::from(BUTTONS).to_string(), "4f971e89-eebd-4455-a8de-9e59040e7347");
        assert_eq!(Guid::from(LID_ACTION).to_string(), "5ca83367-6e45-459f-a27b-476b1d01c936");
    }

    /// Read-only: never writes power settings.
    #[test]
    fn reads_active_scheme_and_lid_action() {
        let scheme = active_scheme().expect("active scheme");
        read_lid(&scheme).expect("lid action");
    }
}
