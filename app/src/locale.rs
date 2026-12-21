use crate::settings::Interval;
use std::ptr::null;
use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::Globalization::{GetDateFormatEx, GetTimeFormatEx, TIME_NOSECONDS};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

#[derive(Clone, Copy)]
pub struct Language(bool);

impl Language {
    pub fn system() -> Self {
        Self(sizeshelf_engine::preferences::polish())
    }

    pub fn text(self, english: &'static str, polish: &'static str) -> &'static str {
        if self.0 {
            polish
        } else {
            english
        }
    }

    pub fn interval(self, interval: Interval) -> &'static str {
        match interval {
            Interval::Manual => self.text("Manual", "Ręcznie"),
            Interval::Hours24 => self.text("Every 24 hours", "Co 24 godziny"),
            Interval::Hours72 => self.text("Every 72 hours", "Co 72 godziny"),
            Interval::Hours168 => self.text("Every 7 days", "Co 7 dni"),
        }
    }

    pub fn bytes(self, bytes: u64) -> String {
        const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
        if bytes < 1024 {
            return format!("{bytes} B");
        }
        let exponent = (bytes.ilog2() / 10) as usize;
        let value = bytes as f64 / (1u64 << (exponent * 10)) as f64;
        let value = format!("{value:.1}");
        let value = if self.0 {
            value.replace('.', ",")
        } else {
            value
        };
        format!("{value} {}", UNITS[exponent])
    }
}

pub fn date_time(unix: i64) -> Option<String> {
    let ticks = unix.checked_add(11_644_473_600)?.checked_mul(10_000_000)?;
    let ft = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut system = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    let mut date = [0; 128];
    let mut time = [0; 128];
    unsafe {
        if FileTimeToSystemTime(&ft, &mut system) == 0
            || SystemTimeToTzSpecificLocalTime(null(), &system, &mut local) == 0
        {
            return None;
        }
        let date_len = GetDateFormatEx(
            null(),
            0,
            &local,
            null(),
            date.as_mut_ptr(),
            date.len() as i32,
            null(),
        );
        let time_len = GetTimeFormatEx(
            null(),
            TIME_NOSECONDS,
            &local,
            null(),
            time.as_mut_ptr(),
            time.len() as i32,
        );
        if date_len == 0 || time_len == 0 {
            return None;
        }
        Some(format!(
            "{} {}",
            String::from_utf16_lossy(&date[..(date_len - 1) as usize]),
            String::from_utf16_lossy(&time[..(time_len - 1) as usize])
        ))
    }
}
