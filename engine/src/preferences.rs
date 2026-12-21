//! Per-user display settings shared by the tray and the settings process.
use std::{io, os::windows::ffi::OsStrExt, ptr::null_mut};
use windows_sys::{
    core::w,
    Win32::{Foundation::*, Globalization::GetUserDefaultUILanguage, System::Registry::*},
};
const KEY: *const u16 = w!("Software\\SizeShelf");
const RUN: *const u16 = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
pub const HOURS: [u32; 4] = [0, 24, 72, 168];
#[derive(Clone, Copy)]
pub enum OptionKey {
    Language,
    Display,
    Interval,
}
impl OptionKey {
    fn name(self) -> *const u16 {
        match self {
            Self::Language => w!("Language"),
            Self::Display => w!("Display"),
            Self::Interval => w!("Interval"),
        }
    }
    pub fn read(self) -> u32 {
        let mut n = 0u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                KEY,
                self.name(),
                RRF_RT_REG_DWORD,
                null_mut(),
                (&mut n as *mut u32).cast(),
                &mut 4,
            )
        };
        self.resolve((status == ERROR_SUCCESS).then_some(n))
    }
    fn resolve(self, saved: Option<u32>) -> u32 {
        if let Some(n) = saved.filter(|&n| {
            n < match self {
                Self::Language => 3,
                Self::Display => 2,
                Self::Interval => 4,
            }
        }) {
            return n;
        }
        if matches!(self, Self::Interval) {
            return std::env::var_os("LOCALAPPDATA")
                .and_then(|p| {
                    std::fs::read_to_string(
                        std::path::PathBuf::from(p).join("SizeShelf/panel-hours.txt"),
                    )
                    .ok()
                })
                .and_then(|v| v.trim().parse::<u32>().ok())
                .and_then(|v| HOURS.iter().position(|&x| x == v))
                .unwrap_or(1) as u32;
        }
        if matches!(self, Self::Language) {
            2
        } else {
            0
        }
    }
    pub fn save(self, n: u32) -> io::Result<()> {
        check(unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                KEY,
                self.name(),
                REG_DWORD,
                (&n as *const u32).cast(),
                4,
            )
        })
    }
}
fn check(rc: u32) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(rc as i32))
    }
}
pub fn polish() -> bool {
    match OptionKey::Language.read() {
        1 => true,
        2 => false,
        _ => unsafe { GetUserDefaultUILanguage() & 0x03ff == 0x15 },
    }
}
fn entries() -> [(*const u16, &'static str, &'static str); 2] {
    [
        (w!("SizeShelf.View"), "sizeshelf-view.exe", ""),
        (w!("SizeShelf.Scheduler"), "sizeshelf.exe", " --scheduler"),
    ]
}
pub fn startup() -> bool {
    entries().iter().all(|(name, _, _)| unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN,
            *name,
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            &mut 0,
        ) == ERROR_SUCCESS
    })
}
pub fn set_startup(on: bool) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    for (name, file, args) in entries() {
        if on {
            let mut value = vec![34u16];
            value.extend(exe.with_file_name(file).as_os_str().encode_wide());
            value.push(34);
            value.extend(args.encode_utf16().chain([0]));
            check(unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    RUN,
                    name,
                    REG_SZ,
                    value.as_ptr().cast(),
                    (value.len() * 2) as u32,
                )
            })?;
        } else {
            let rc = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, name) };
            if rc != ERROR_FILE_NOT_FOUND {
                check(rc)?;
            }
        }
    }
    Ok(())
}

#[test]
fn english_is_default_and_explicit_languages_survive_upgrades() {
    let key = OptionKey::Language;
    assert_eq!(key.resolve(None), 2);
    assert_eq!(key.resolve(Some(99)), 2);
    for value in 0..=2 {
        assert_eq!(key.resolve(Some(value)), value);
    }
}
