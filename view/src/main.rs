#![windows_subsystem = "windows"]
//! A window-event listener, a shell STA and a single low-priority indexer.
//! No filesystem watchers or periodic polling are needed for desktop navigation.
mod background;
mod panel;
mod tray;

use sizeshelf_engine::Reader;
use sizeshelf_view::{publish, window_path, Snapshots};
use std::{
    collections::HashMap,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicIsize, AtomicPtr, AtomicU32, Ordering::Relaxed},
        mpsc::{channel, Sender},
        Mutex, OnceLock,
    },
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::*,
        Storage::FileSystem::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Accessibility::*,
            HiDpi::*,
            Shell::{SHGetSettings, SHELLFLAGSTATE, SSF_SHOWALLOBJECTS},
            WindowsAndMessaging::*,
        },
    },
};

const CLASS: *const u16 = w!("SizeShelf.ViewHost.v1");
const WAKE: u32 = WM_APP + 10;
const DRAW: u32 = WM_APP + 11;
const NOTIFY: u32 = WM_APP + 12;
const FOCUS: u32 = WM_APP + 13;
const POSITION: u32 = WM_APP + 14;
const PREVIEW: usize = 1;
const INDEX: usize = 2;
const PROGRESS: usize = 3;
const DEADLINE: usize = 4;
static READY: AtomicU32 = AtomicU32::new(0);
static HOST: AtomicPtr<std::ffi::c_void> = AtomicPtr::new(null_mut());
static OWNER: AtomicIsize = AtomicIsize::new(0);
static HOURS: AtomicU32 = AtomicU32::new(24);
static DB: OnceLock<PathBuf> = OnceLock::new();
static TX: OnceLock<Sender<Job>> = OnceLock::new();
static NEXT: Mutex<Option<Display>> = Mutex::new(None);
static CURRENT: Mutex<Option<PathBuf>> = Mutex::new(None);
struct Display {
    owner: isize,
    path: PathBuf,
    rows: Vec<panel::Row>,
    busy: bool,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Preview,
    Index,
    Progress,
    Refresh,
}
struct Job {
    owner: isize,
    action: Action,
    expected: Option<PathBuf>,
}

fn post(msg: u32, wp: usize) {
    let h = HOST.load(Relaxed);
    if !h.is_null() {
        unsafe {
            PostMessageW(h, msg, wp, 0);
        }
    }
}
fn panel_updated() {
    post(NOTIFY, 0)
}
fn send(action: Action) {
    let owner = OWNER.load(Relaxed);
    let expected = if action == Action::Refresh {
        CURRENT.lock().unwrap().clone()
    } else {
        None
    };
    if owner != 0 {
        if let Some(tx) = TX.get() {
            let _ = tx.send(Job {
                owner,
                action,
                expected,
            });
        }
    }
}
fn open_settings() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe.with_file_name("sizeshelf.exe"))
            .arg("--settings")
            .spawn();
    }
}
fn refresh_panel() {
    send(Action::Refresh)
}
fn set_hours(hours: u32) {
    if !matches!(hours, 0 | 24 | 72 | 168) {
        return;
    }
    HOURS.store(hours, Relaxed);
    if hours == 0 {
        background::cancel();
    }
    unsafe {
        arm_deadline(HOST.load(Relaxed));
    }
    send(Action::Index);
}

fn local_fixed(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    let mut drive = [0u16; 4];
    for (c, v) in drive.iter_mut().take(3).zip(path.as_os_str().encode_wide()) {
        *c = v;
    }
    drive[1] == 58 && drive[2] == 92 && unsafe { GetDriveTypeW(drive.as_ptr()) } == 3
}
struct Source(Reader);
impl Snapshots for Source {
    fn children(&self, parent: &Path) -> Vec<sizeshelf_engine::ChildSize> {
        if !local_fixed(parent) {
            return vec![];
        }
        self.0
            .child_sizes(parent)
            .unwrap_or_default()
            .into_iter()
            .filter(|row| !row.is_partial())
            .collect()
    }
}
fn apply(path: &Path, active_only: bool) -> bool {
    let Ok(reader) = Reader::open(path) else {
        return false;
    };
    publish(&Source(reader), active_only).is_ok_and(|s| s.errors == 0 && s.confirmed > 0)
}
fn visible_directory(attrs: u32, hidden: bool) -> bool {
    attrs & FILE_ATTRIBUTE_DIRECTORY != 0
        && attrs
            & (FILE_ATTRIBUTE_REPARSE_POINT
                | FILE_ATTRIBUTE_OFFLINE
                | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
            == 0
        && (attrs & FILE_ATTRIBUTE_HIDDEN == 0 || (hidden && attrs & FILE_ATTRIBUTE_SYSTEM == 0))
}
// Only enumerate the immediate level. Recursive work is deferred until the
// user stays on a path, and never happens on the shell thread.
#[cfg(test)]
fn list(parent: &Path) -> Vec<PathBuf> {
    contents(parent, &mut Vec::new()).0
}
fn contents(parent: &Path, files: &mut Vec<panel::Row>) -> (Vec<PathBuf>, bool) {
    files.clear();
    let include_files = tray::COLUMN.load(Relaxed) == 0;
    let mut flags = SHELLFLAGSTATE::default();
    unsafe { SHGetSettings(&mut flags, SSF_SHOWALLOBJECTS) }
    let hidden = flags._bitfield & 1 != 0;
    let mut dirs = Vec::new();
    if let Ok(entries) = std::fs::read_dir(parent) {
        for child in entries.flatten() {
            let Ok(meta) = child.metadata() else { continue };
            let attrs = meta.file_attributes();
            if visible_directory(attrs, hidden) {
                dirs.push(child.path());
            } else if include_files
                && meta.is_file()
                && visible_directory(attrs | FILE_ATTRIBUTE_DIRECTORY, hidden)
            {
                files.push(panel::Row {
                    name: child.file_name(),
                    bytes: Some(meta.len()),
                    partial: false,
                    is_dir: false,
                });
            }
        }
    }
    dirs.sort_unstable();
    (dirs, include_files)
}

fn rows(db: &Path, parent: &Path, dirs: &[PathBuf]) -> Vec<panel::Row> {
    let mut saved: HashMap<_, _> = Reader::open(db)
        .and_then(|r| r.child_sizes(parent))
        .unwrap_or_default()
        .into_iter()
        .map(|s| (s.path().to_owned(), s))
        .collect();
    dirs.iter()
        .map(|p| {
            let entry = saved.remove(p);
            let partial = entry.as_ref().is_some_and(|s| s.is_partial());
            // A partial scan with no known bytes cannot establish emptiness.
            let bytes = entry
                .and_then(|s| s.verified_bytes())
                .filter(|n| !partial || *n != 0);
            panel::Row {
                is_dir: true,
                name: p.file_name().unwrap_or_default().to_owned(),
                bytes,
                partial,
            }
        })
        .collect()
}
fn worker(default_db: PathBuf, rx: std::sync::mpsc::Receiver<Job>) {
    unsafe {
        if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
            return;
        }
    }
    let mut last = None;
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut have_files = false;
    while let Ok(job) = rx.recv() {
        if job.owner != OWNER.load(Relaxed) {
            continue;
        }
        let Some(parent) = window_path(job.owner).filter(|p| local_fixed(p)) else {
            if job.owner == OWNER.load(Relaxed) {
                background::cancel();
                last = None;
                dirs.clear();
                post(DRAW, job.owner as usize);
            }
            continue;
        };
        if job.expected.as_ref().is_some_and(|p| p != &parent) {
            continue;
        }
        let changed = last.as_ref() != Some(&parent);
        if changed {
            background::cancel();
            last = Some(parent.clone());
        }
        let column = tray::COLUMN.load(Relaxed) != 0;
        if changed || job.action != Action::Progress || have_files == column {
            (dirs, have_files) = contents(&parent, &mut files);
        }
        if job.owner != OWNER.load(Relaxed) {
            continue;
        }
        let Ok(path) = sizeshelf_engine::database_path(default_db.parent().unwrap()) else {
            background::cancel();
            post(DRAW, job.owner as usize);
            continue;
        };
        if matches!(job.action, Action::Index | Action::Refresh)
            && (column || !panel::dismissed() || job.action == Action::Refresh)
        {
            background::request(
                &path,
                &parent,
                dirs.clone(),
                HOURS.load(Relaxed),
                job.action == Action::Refresh,
            );
        }
        let busy = background::busy(&parent);
        if column {
            if !busy && job.owner == OWNER.load(Relaxed) {
                apply(&path, true);
            }
            continue;
        }
        let mut items = rows(&path, &parent, &dirs);
        items.extend(files.iter().map(|f| panel::Row {
            name: f.name.clone(),
            bytes: f.bytes,
            partial: false,
            is_dir: false,
        }));
        let display = Display {
            owner: job.owner,
            path: parent.clone(),
            rows: items,
            busy,
        };
        *NEXT.lock().unwrap() = Some(display);
        post(DRAW, 0);
    }
    unsafe { CoUninitialize() }
}

unsafe fn explorer(hwnd: HWND) -> bool {
    if hwnd.is_null() || IsIconic(hwnd) != 0 {
        return false;
    }
    let mut name = [0u16; 32];
    let len = GetClassNameW(hwnd, name.as_mut_ptr(), 32);
    len == 13
        && name[..13]
            .iter()
            .copied()
            .eq("CabinetWClass".encode_utf16())
}
unsafe extern "system" fn event(
    _: HWINEVENTHOOK,
    kind: u32,
    hwnd: HWND,
    obj: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    if kind == EVENT_SYSTEM_FOREGROUND || kind == EVENT_SYSTEM_MINIMIZESTART {
        post(FOCUS, 0);
        return;
    }
    if hwnd.is_null() || child != 0 || !(obj == OBJID_WINDOW || obj == OBJID_CLIENT) {
        return;
    }
    let owner = OWNER.load(Relaxed) as HWND;
    if owner.is_null() {
        return;
    }
    if kind == EVENT_SYSTEM_MOVESIZEEND || kind == EVENT_OBJECT_LOCATIONCHANGE {
        if hwnd == owner && obj == OBJID_WINDOW {
            post(POSITION, 0);
        }
        return;
    }
    if kind == EVENT_OBJECT_NAMECHANGE && owner != hwnd {
        return;
    }
    if GetAncestor(hwnd, GA_ROOT) == owner {
        post(WAKE, 0);
    }
}
unsafe fn arm_deadline(hwnd: HWND) {
    KillTimer(hwnd, DEADLINE);
    let h = HOURS.load(Relaxed);
    if h != 0 {
        SetTimer(hwnd, DEADLINE, h * 3_600_000, None);
    }
}
unsafe fn focus(hwnd: HWND) {
    let fg = GetForegroundWindow();
    if panel::is_panel(fg) {
        return;
    }
    let next = if explorer(fg) { fg as isize } else { 0 };
    if next != 0 {
        tray::LAST.store(next, Relaxed);
    }
    if next != OWNER.swap(next, Relaxed) {
        panel::hide();
        *CURRENT.lock().unwrap() = None;
        KillTimer(hwnd, PREVIEW);
        KillTimer(hwnd, INDEX);
        KillTimer(hwnd, DEADLINE);
    }
    if next != 0 {
        if tray::COLUMN.load(Relaxed) != 0 {
            arm_deadline(hwnd);
        }
        post(WAKE, 0);
    }
}
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        tray::CALLBACK => {
            tray::click(hwnd, lp as u32);
            0
        }
        m if m >= 0xc000 && m == tray::CREATED.load(Relaxed) => {
            tray::icon(hwnd, windows_sys::Win32::UI::Shell::NIM_ADD);
            0
        }
        m if m >= 0xc000 && m == tray::CHANGED.load(Relaxed) => {
            tray::reload(hwnd);
            0
        }
        WM_DESTROY => {
            tray::icon(hwnd, windows_sys::Win32::UI::Shell::NIM_DELETE);
            PostQuitMessage(0);
            0
        }
        FOCUS => {
            focus(hwnd);
            0
        }
        POSITION => {
            let owner = OWNER.load(Relaxed) as HWND;
            if explorer(owner) {
                panel::reposition(owner);
            } else {
                panel::hide();
            }
            0
        }
        DRAW => {
            if wp != 0 {
                if wp as isize == OWNER.load(Relaxed) {
                    panel::hide();
                    *CURRENT.lock().unwrap() = None;
                    KillTimer(hwnd, DEADLINE);
                }
                return 0;
            }
            let display = NEXT.lock().unwrap().take();
            if let Some(d) = display {
                if d.owner == OWNER.load(Relaxed) && explorer(d.owner as HWND) {
                    let mut current = CURRENT.lock().unwrap();
                    if current.as_ref() != Some(&d.path) {
                        arm_deadline(hwnd);
                    }
                    *current = Some(d.path.clone());
                    drop(current);
                    if tray::COLUMN.load(Relaxed) != 0 {
                        return 0;
                    }
                    panel::show(
                        d.owner as HWND,
                        &d.path,
                        d.rows,
                        sizeshelf_engine::preferences::polish(),
                        d.busy,
                    );
                }
            }
            0
        }
        WM_TIMER => {
            KillTimer(hwnd, wp);
            match wp {
                PREVIEW => send(Action::Preview),
                INDEX => send(Action::Index),
                PROGRESS => send(Action::Progress),
                DEADLINE => {
                    send(Action::Index);
                    arm_deadline(hwnd);
                }
                _ => {}
            }
            0
        }
        WAKE => {
            SetTimer(hwnd, PREVIEW, 150, None);
            SetTimer(hwnd, INDEX, 1700, None);
            0
        }
        NOTIFY => {
            SetTimer(hwnd, PROGRESS, 150, None);
            0
        }
        m if m >= 0xc000 && m == READY.load(Relaxed) => {
            SetTimer(hwnd, PREVIEW, 300, None);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
unsafe fn host(path: PathBuf) -> bool {
    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    let _ = DB.set(path.clone());
    if !FindWindowW(CLASS, null()).is_null() {
        return true;
    }
    let instance = GetModuleHandleW(null());
    let class = WNDCLASSW {
        lpfnWndProc: Some(proc),
        lpszClassName: CLASS,
        hInstance: instance,
        ..Default::default()
    };
    READY.store(
        RegisterWindowMessageW(w!("SizeShelf.SnapshotReady.v1")),
        Relaxed,
    );
    if RegisterClassW(&class) == 0 {
        return false;
    }
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW,
        CLASS,
        CLASS,
        WS_POPUP,
        0,
        0,
        0,
        0,
        null_mut(),
        null_mut(),
        instance,
        null(),
    );
    if hwnd.is_null() {
        return false;
    }
    HOST.store(hwnd, Relaxed);
    let (tx, rx) = channel();
    let _ = TX.set(tx);
    std::thread::spawn(move || worker(path, rx));
    let hooks = [
        EVENT_SYSTEM_FOREGROUND,
        EVENT_SYSTEM_MOVESIZEEND,
        EVENT_SYSTEM_MINIMIZESTART,
        EVENT_OBJECT_LOCATIONCHANGE,
        EVENT_OBJECT_REORDER,
        EVENT_OBJECT_NAMECHANGE,
        EVENT_OBJECT_SHOW,
    ]
    .map(|kind| {
        SetWinEventHook(
            kind,
            kind,
            null_mut(),
            Some(event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    });
    if hooks.iter().all(|h| h.is_null()) {
        return false;
    }
    tray::start(hwnd);
    let mut msg = MSG::default();
    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
        if panel::translate_dialog(&msg) {
            continue;
        }
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    background::shutdown();
    for h in hooks {
        if !h.is_null() {
            UnhookWinEvent(h);
        }
    }
    true
}
fn main() -> std::process::ExitCode {
    let Some(appdata) = std::env::var_os("LOCALAPPDATA") else {
        return std::process::ExitCode::FAILURE;
    };
    let path = PathBuf::from(appdata).join("SizeShelf/sizes.db");
    let ok = unsafe {
        match std::env::args_os()
            .nth(1)
            .and_then(|x| x.into_string().ok())
            .as_deref()
        {
            Some("--once") => {
                if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
                    return std::process::ExitCode::FAILURE;
                }
                let result = sizeshelf_engine::database_path(path.parent().unwrap())
                    .is_ok_and(|db| apply(&db, false));
                CoUninitialize();
                result
            }
            Some("--stop") => {
                let hwnd = FindWindowW(CLASS, null());
                hwnd.is_null() || PostMessageW(hwnd, WM_CLOSE, 0, 0) != 0
            }
            None => host(path),
            _ => false,
        }
    };
    std::process::ExitCode::from(u8::from(!ok))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn file_rows_use_directory_metadata() {
        let folder = std::env::temp_dir().join(format!("sizeshelf-files-{}", std::process::id()));
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("small.txt"), b"abc").unwrap();
        let mut files = vec![];
        let (dirs, enabled) = contents(&folder, &mut files);
        assert!(dirs.is_empty() && enabled);
        assert_eq!(files.len(), 1);
        assert!(!files[0].is_dir);
        assert_eq!(files[0].bytes, Some(3));
        std::fs::remove_file(folder.join("small.txt")).unwrap();
        std::fs::remove_dir(folder).unwrap();
    }
    #[test]
    fn ignore_files_links_cloud_and_protected_entries() {
        let d = FILE_ATTRIBUTE_DIRECTORY;
        assert!(visible_directory(d, false));
        assert!(!visible_directory(FILE_ATTRIBUTE_NORMAL, true));
        assert!(!visible_directory(d | FILE_ATTRIBUTE_REPARSE_POINT, true));
        assert!(!visible_directory(d | FILE_ATTRIBUTE_OFFLINE, true));
        assert!(!visible_directory(d | FILE_ATTRIBUTE_HIDDEN, false));
        assert!(visible_directory(d | FILE_ATTRIBUTE_HIDDEN, true));
        assert!(!visible_directory(
            d | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM,
            true
        ));
    }
    #[test]
    fn popup_preserves_saved_totals_across_navigation() {
        use std::{fs, sync::atomic::AtomicBool};
        let root = std::env::temp_dir().join(format!(
            "sizeshelf-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = root.join("state/sizes.db");
        let parent = root.join("My view");
        let child = parent.join("Ścieżka");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir(parent.join("Empty")).unwrap();
        fs::write(child.join("a"), b"abc").unwrap();
        let dirs = list(&parent);
        assert_eq!(dirs.len(), 2);
        assert!(rows(&db, &parent, &dirs)
            .iter()
            .all(|row| row.bytes.is_none()));
        assert!(!db.exists());
        sizeshelf_engine::scan_background(&db, &child, &AtomicBool::new(false)).unwrap();
        let saved = fs::read(&db).unwrap();
        fs::write(child.join("a"), b"abcdef").unwrap();
        for _ in 0..20 {
            let r = rows(&db, &parent, &dirs);
            assert!(r.iter().any(|row| row.bytes == Some(3) && !row.partial));
            assert!(r.iter().any(|row| row.bytes.is_none()));
        }
        assert_eq!(saved, fs::read(&db).unwrap());
        fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(test)]
mod worker_tests {
    use super::*;
    use std::{
        fs, thread,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };
    #[test]
    fn auto_index_reuses_previous_totals_and_manual_refresh_is_explicit() {
        let home = std::env::temp_dir().join(format!(
            "sizeshelf-auto-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = home.join("state/sizes.db");
        let parent = home.join("browse");
        let child = parent.join("Subdirectory");
        let file = child.join("file");
        fs::create_dir_all(&child).unwrap();
        fs::write(&file, b"12345").unwrap();
        let request = |hours, force| {
            background::request(&db, &parent, list(&parent), hours, force);
            let stop = Instant::now() + Duration::from_secs(8);
            while background::busy(&parent) && Instant::now() < stop {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(!background::busy(&parent));
        };
        request(0, false);
        assert!(!db.exists());
        request(24, false);
        let size = || Reader::open(&db).unwrap().size(&child).unwrap();
        assert_eq!(size(), Some(5));
        fs::write(&file, b"123456789").unwrap();
        let stamp = fs::metadata(&db).unwrap().modified().unwrap();
        for interval in [72, 168, 24, 0] {
            request(interval, false);
        }
        assert_eq!(size(), Some(5));
        assert_eq!(fs::metadata(&db).unwrap().modified().unwrap(), stamp);
        request(0, true);
        assert_eq!(size(), Some(9));
        fs::remove_dir_all(&home).unwrap();
    }
}
