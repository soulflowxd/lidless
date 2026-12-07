//! Windows ACPI thermal-zone temperature via PDH, no admin and no driver.
//! Counter: \Thermal Zone Information(*)\High Precision Temperature (tenths of Kelvin),
//! falling back to \Thermal Zone Information(*)\Temperature (Kelvin). Returns the hottest
//! zone in °C, ignoring values outside 15..=125. This is a thermal-zone reading, not a CPU
//! die sensor; callers must label it that way.

use crate::win::wide;
use windows_sys::Win32::System::Performance::{
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE,
    PDH_MORE_DATA, PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
    PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};

const HIGH_PRECISION: &str = r"\Thermal Zone Information(*)\High Precision Temperature";
const LOW_PRECISION: &str = r"\Thermal Zone Information(*)\Temperature";
/// PDH_FMT_NOCAP100: never clamp the formatted value to 100.
const PDH_FMT_NOCAP100: u32 = 0x0000_8000;
const ERROR_SUCCESS: u32 = 0;

/// Units the opened counter reports in.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Unit {
    TenthsKelvin,
    Kelvin,
}

struct Open {
    query: isize,
    counter: isize,
    unit: Unit,
}

#[derive(Default)]
pub struct Thermal {
    // PDH query/counter handles, opened lazily on first read; once opening fails the
    // monitor stays unavailable (returns None) without retrying every poll.
    open: Option<Open>,
    unavailable: bool,
    /// Reused PDH_FMT_COUNTERVALUE_ITEM_W array buffer (u64 elements keep it 8-aligned).
    buf: Vec<u64>,
}

/// Raw counter value to °C.
fn to_celsius(raw: f64, unit: Unit) -> f64 {
    let kelvin = match unit {
        Unit::TenthsKelvin => raw / 10.0,
        Unit::Kelvin => raw,
    };
    kelvin - 273.15
}

/// Plausible thermal-zone reading (filters 0 K / 2732 placeholders and garbage).
fn plausible(celsius: f64) -> bool {
    (15.0..=125.0).contains(&celsius)
}

fn open_query() -> Option<Open> {
    let mut query: isize = 0;
    // SAFETY: null data source = live data; query is a valid out pointer.
    if unsafe { PdhOpenQueryW(std::ptr::null(), 0, &mut query) } != ERROR_SUCCESS {
        return None;
    }
    for (path, unit) in [(HIGH_PRECISION, Unit::TenthsKelvin), (LOW_PRECISION, Unit::Kelvin)] {
        let path = wide(path);
        let mut counter: isize = 0;
        // SAFETY: query is open, path is NUL-terminated, counter is a valid out pointer.
        if unsafe { PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut counter) } == ERROR_SUCCESS
        {
            return Some(Open { query, counter, unit });
        }
    }
    // SAFETY: query was opened above and is not used again.
    unsafe { PdhCloseQuery(query) };
    None
}

impl Thermal {
    pub fn new() -> Self {
        Self::default()
    }

    /// Hottest valid zone in °C, or None when unavailable.
    pub fn read_celsius(&mut self) -> Option<f32> {
        if self.unavailable {
            return None;
        }
        if self.open.is_none() {
            match open_query() {
                Some(open) => self.open = Some(open),
                None => {
                    self.unavailable = true;
                    return None;
                }
            }
        }
        let open = self.open.as_ref()?;
        // SAFETY: query handle is open.
        if unsafe { PdhCollectQueryData(open.query) } != ERROR_SUCCESS {
            return None;
        }
        let format = PDH_FMT_DOUBLE | PDH_FMT_NOCAP100;
        let mut hottest: Option<f64> = None;
        // Two-call size pattern; retried once if instances appear between the calls.
        for _ in 0..3 {
            let mut bytes = (self.buf.len() * 8) as u32;
            let mut count = 0u32;
            let items = if self.buf.is_empty() {
                std::ptr::null_mut()
            } else {
                self.buf.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>()
            };
            // SAFETY: items points to `bytes` writable bytes (or is null with bytes == 0).
            let status = unsafe {
                PdhGetFormattedCounterArrayW(open.counter, format, &mut bytes, &mut count, items)
            };
            if status == PDH_MORE_DATA {
                self.buf.resize((bytes as usize).div_ceil(8).max(1), 0);
                continue;
            }
            if status != ERROR_SUCCESS || items.is_null() {
                return None;
            }
            // SAFETY: on success PDH wrote `count` items at the start of the buffer.
            let items = unsafe { std::slice::from_raw_parts(items, count as usize) };
            for item in items {
                let status = item.FmtValue.CStatus;
                if status != PDH_CSTATUS_VALID_DATA && status != PDH_CSTATUS_NEW_DATA {
                    continue;
                }
                // SAFETY: PDH_FMT_DOUBLE selects the doubleValue member.
                let raw = unsafe { item.FmtValue.Anonymous.doubleValue };
                let celsius = to_celsius(raw, open.unit);
                if plausible(celsius) {
                    hottest = Some(hottest.map_or(celsius, |h| h.max(celsius)));
                }
            }
            break;
        }
        hottest.map(|c| c as f32)
    }

    /// Release PDH handles (called when the thermal guard is turned off). A later
    /// read_celsius() may reopen.
    pub fn close(&mut self) {
        if let Some(open) = self.open.take() {
            // SAFETY: the query is open and owned by us; closing it also frees the counter.
            unsafe { PdhCloseQuery(open.query) };
        }
        self.unavailable = false;
        self.buf = Vec::new();
    }
}

impl Drop for Thermal {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thermal_kelvin_conversion() {
        assert!((to_celsius(3272.0, Unit::TenthsKelvin) - 54.05).abs() < 1e-9);
        assert!((to_celsius(327.0, Unit::Kelvin) - 53.85).abs() < 1e-9);
        assert!((to_celsius(2731.5, Unit::TenthsKelvin)).abs() < 1e-9);
        assert!(!plausible(to_celsius(0.0, Unit::Kelvin)));
        assert!(!plausible(to_celsius(2732.0, Unit::TenthsKelvin)));
        assert!(plausible(15.0) && plausible(125.0) && !plausible(125.01));
    }

    #[test]
    fn thermal_reading_is_none_or_plausible() {
        let mut t = Thermal::new();
        for _ in 0..2 {
            let reading = t.read_celsius();
            println!("thermal zone reading: {reading:?}");
            if let Some(c) = reading {
                assert!((15.0..=125.0).contains(&c), "{c}");
            }
        }
        t.close();
        assert!(t.open.is_none() && !t.unavailable);
        let again = t.read_celsius();
        if let Some(c) = again {
            assert!((15.0..=125.0).contains(&c), "{c}");
        }
    }
}
