use super::*;
use sizeshelf_engine::preferences::{self, OptionKey};
use windows_sys::Win32::UI::Shell::*;

pub const CALLBACK: u32 = WM_APP + 20;
pub static CREATED: AtomicU32 = AtomicU32::new(0);
pub static CHANGED: AtomicU32 = AtomicU32::new(0);
pub static LAST: AtomicIsize = AtomicIsize::new(0);
pub static COLUMN: AtomicU32 = AtomicU32::new(0);
pub unsafe fn icon(hwnd: HWND, op: u32) {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: CALLBACK,
        hIcon: LoadIconW(GetModuleHandleW(null()), 101 as *const u16),
        ..Default::default()
    };
    for (dest, c) in data.szTip.iter_mut().zip("SizeShelf".encode_utf16()) {
        *dest = c;
    }
    Shell_NotifyIconW(op, &data);
}
pub unsafe fn start(hwnd: HWND) {
    CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Relaxed);
    CHANGED.store(
        RegisterWindowMessageW(w!("SizeShelf.Preferences.v1")),
        Relaxed,
    );
    icon(hwnd, NIM_ADD);
    reload(hwnd);
}
pub unsafe fn reload(hwnd: HWND) {
    COLUMN.store(OptionKey::Display.read(), Relaxed);
    panel::hide();
    panel::reopen();
    set_hours(preferences::HOURS[OptionKey::Interval.read() as usize]);
    focus(hwnd);
}
pub unsafe fn click(hwnd: HWND, event: u32) {
    if event == WM_LBUTTONUP {
        open_settings();
        return;
    }
    if event != WM_RBUTTONUP && event != WM_CONTEXTMENU {
        return;
    }
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let pl = preferences::polish();
    let label = |en, polish| if pl { polish } else { en };
    let item = |id, txt: &str, checked, enabled| {
        let text: Vec<_> = txt.encode_utf16().chain([0]).collect();
        AppendMenuW(
            menu,
            MF_STRING | if checked { MF_CHECKED } else { 0 } | if enabled { 0 } else { MF_GRAYED },
            id,
            text.as_ptr(),
        );
    };
    let column = COLUMN.load(Relaxed) != 0;
    let startup = preferences::startup();
    let last = LAST.load(Relaxed) as HWND;
    item(
        1,
        label("Show popup", "Pokaż okno podręczne"),
        !column,
        true,
    );
    item(
        2,
        label("Explorer column", "Kolumna Eksploratora"),
        column,
        true,
    );
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    item(
        3,
        label(
            "Refresh last Explorer window",
            "Odśwież ostatnie okno Eksploratora",
        ),
        false,
        explorer(last),
    );
    item(
        4,
        label("Start with Windows", "Uruchom z Windows"),
        startup,
        true,
    );
    item(5, label("Settings…", "Ustawienia…"), false, true);
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    item(6, label("Exit", "Zakończ"), false, true);
    let mut pt = POINT::default();
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    let id = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        hwnd,
        null(),
    );
    DestroyMenu(menu);
    PostMessageW(hwnd, WM_NULL, 0, 0);
    let result = match id {
        1 | 2 => OptionKey::Display.save(id as u32 - 1),
        3 if explorer(last) => {
            panel::reopen();
            SetForegroundWindow(last);
            focus(hwnd);
            if OWNER.load(Relaxed) == last as isize {
                send(Action::Refresh);
            }
            return;
        }
        4 => preferences::set_startup(!startup),
        5 => {
            open_settings();
            return;
        }
        6 => {
            if let Ok(exe) = std::env::current_exe() {
                let _ = std::process::Command::new(exe.with_file_name("sizeshelf.exe"))
                    .arg("--stop-scheduler")
                    .spawn();
            }
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
            return;
        }
        _ => return,
    };
    if result.is_err() {
        MessageBoxW(
            hwnd,
            w!("Could not save settings."),
            w!("SizeShelf"),
            MB_ICONERROR,
        );
    }
    reload(hwnd);
    if matches!(id, 1 | 2) && explorer(last) {
        SetForegroundWindow(last);
    }
}
