//! A view-only bridge. The shell owns the transient values. No Explorer DLL,
//! registry property handler or changes to filesystem attributes are involved.
use sizeshelf_engine::ChildSize;
use std::{
    ffi::OsString,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
};
use windows::Win32::System::SystemServices::SFGAO_FOLDER;
use windows::{
    core::*,
    Win32::{
        Foundation::*,
        System::{
            Com::{StructuredStorage::*, *},
            Variant::*,
        },
        UI::Shell::*,
    },
};

const SIZE: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xb725f130_47ef_101a_a5f1_02608c9eebac),
    pid: 12,
};

// Every PIDL and display string returned by these shell methods is allocated
// by the COM task allocator, including on early exits after navigation.
struct TaskMem<T>(*mut T);
impl<T> Drop for TaskMem<T> {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast())) }
    }
}
fn local(path: &Path) -> bool {
    let mut s = path.as_os_str().encode_wide();
    matches!(s.next(), Some(65..=90 | 97..=122)) && s.next() == Some(58) && s.next() == Some(92)
}

pub trait Snapshots {
    /// Retrieve names of measured children from the index, never from a directory walk.
    fn children(&self, parent: &Path) -> Vec<ChildSize>;
}

fn matches_size(value: &PROPVARIANT, bytes: u64) -> bool {
    // PROPVARIANT comparison supports type coercion. In the Size column an
    // empty variant and a numeric zero must always be different.
    unsafe {
        let v = &value.Anonymous.Anonymous;
        v.vt == VT_UI8 && v.Anonymous.uhVal == bytes
    }
}
#[derive(Default, Debug)]
pub struct Stats {
    pub views: usize,
    pub changed: usize,
    pub confirmed: usize,
    pub errors: usize,
}

unsafe fn root(view: &IFolderView2) -> Result<PathBuf> {
    let folder: IPersistFolder2 = view.GetFolder()?;
    let id = TaskMem(folder.GetCurFolder()?);
    let name = TaskMem(SHGetNameFromIDList(id.0, SIGDN_FILESYSPATH)?.0);
    Ok(PathBuf::from(OsString::from_wide(PWSTR(name.0).as_wide())))
}

/// Resolve one top-level Explorer window on the current COM thread. PIDLs
/// let us ignore localized breadcrumb labels and non-filesystem views.
pub fn window_path(owner: isize) -> Option<PathBuf> {
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GA_ROOT};
    unsafe {
        let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL).ok()?;
        for i in 0..windows.Count().ok()? {
            let resolve = || -> Result<Option<PathBuf>> {
                let sp: IServiceProvider = windows.Item(&VARIANT::from(i))?.cast()?;
                let browser: IShellBrowser = sp.QueryService(&SID_STopLevelBrowser)?;
                if GetAncestor(browser.GetWindow()?, GA_ROOT).0 as isize != owner {
                    return Ok(None);
                }
                let view: IFolderView2 = browser.QueryActiveShellView()?.cast()?;
                let path = root(&view)?;
                Ok(local(&path).then_some(path))
            };
            if let Ok(Some(path)) = resolve() {
                return Some(path);
            }
        }
    }
    None
}

unsafe fn visit(
    ws: &IShellWindows,
    index: i32,
    db: &dyn Snapshots,
    stats: &mut Stats,
    active_only: bool,
) -> Result<()> {
    let sp: IServiceProvider = ws.Item(&VARIANT::from(index))?.cast()?;
    let browser: IShellBrowser = sp.QueryService(&SID_STopLevelBrowser)?;
    if active_only {
        use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GetForegroundWindow, GA_ROOT};
        let window = browser.GetWindow()?;
        if GetAncestor(window, GA_ROOT) != GetForegroundWindow() {
            return Ok(());
        }
    }
    let view: IFolderView2 = browser.QueryActiveShellView()?.cast()?;
    let Ok(parent) = root(&view) else {
        return Ok(());
    };
    if !local(&parent) {
        return Ok(());
    }
    stats.views += 1;
    let folder: IShellFolder = view.GetFolder()?;
    let mut entries = db.children(&parent);
    if entries.is_empty() {
        return Ok(());
    }
    // Avoid resolving out-of-scope paths even with a corrupted local index.
    for (n, child) in entries.drain(..).enumerate() {
        let path = child.path();
        if n % 16 == 0 && root(&view)? != parent {
            break;
        }
        if path.parent() != Some(&parent) {
            continue;
        }
        let Some(name) = path.file_name() else {
            continue;
        };
        let wide: Vec<_> = name.encode_wide().chain(Some(0)).collect();
        if wide[..wide.len() - 1]
            .iter()
            .any(|c| matches!(c, 0 | 58 | 47 | 92))
        {
            continue;
        }
        let Some(bytes) = child.verified_bytes() else {
            continue;
        };
        let mut ptr = std::ptr::null_mut();
        let mut attrs = SFGAO_FOLDER.0;
        if folder
            .ParseDisplayName(
                HWND::default(),
                None,
                PCWSTR(wide.as_ptr()),
                None,
                &mut ptr,
                &mut attrs,
            )
            .is_err()
        {
            continue;
        }
        let id = TaskMem(ptr);
        if id.0.is_null() || attrs & SFGAO_FOLDER.0 == 0 {
            continue;
        }
        let item = PROPVARIANT::from(bytes);
        if view
            .GetViewProperty(id.0, &SIZE)
            .is_ok_and(|value| matches_size(&value, bytes))
        {
            stats.confirmed += 1;
            continue;
        }
        if view.SetViewProperty(id.0, &SIZE, &item).is_ok() {
            stats.changed += 1;
            if view
                .GetViewProperty(id.0, &SIZE)
                .is_ok_and(|v| matches_size(&v, bytes))
            {
                stats.confirmed += 1
            }
        } else {
            stats.errors += 1
        }
    }
    Ok(())
}
/// Call from a COM apartment. A closing window must not interrupt other views.
pub fn publish(db: &dyn Snapshots, active_only: bool) -> Result<Stats> {
    let mut stats = Stats::default();
    unsafe {
        let ws: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)?;
        for i in 0..ws.Count()? {
            let _ = visit(&ws, i, db, &mut stats, active_only);
        }
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths() {
        assert!(local(Path::new(r"D:\Example")));
        for p in [r"\\server\share", r"\\?\C:\", r"C:example", r"relative"] {
            assert!(!local(Path::new(p)));
        }
    }
    #[test]
    fn zero_is_not_missing() {
        let zero = PROPVARIANT::from(0u64);
        assert!(matches_size(&zero, 0));
        assert!(!matches_size(&PROPVARIANT::default(), 0));
        assert!(!matches_size(&zero, 1));
        assert_ne!(unsafe { zero.Anonymous.Anonymous.vt }, VT_EMPTY);
        assert_eq!(unsafe { zero.Anonymous.Anonymous.vt }, VT_UI8);
    }
}
