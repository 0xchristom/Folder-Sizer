use crate::locale::{date_time, Language};
use crate::measure::{self, Outcome};
use crate::settings::{same_path, Interval, Root, Store};
use crate::{absolute, wide};
use sizeshelf_engine::preferences::{self, OptionKey};
use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::Instant;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus, VK_RETURN};
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const ID_PATH: usize = 100;
const ID_BROWSE: usize = 101;
const ID_ADD: usize = 102;
const ID_LIST: usize = 103;
const ID_INTERVAL: usize = 104;
const ID_REMOVE: usize = 105;
const ID_SCAN: usize = 106;
const ID_STOP: usize = 107;
const LANGUAGE: usize = 110;
const DISPLAY: usize = 111;
const FREQUENCY: usize = 112;
const STARTUP: usize = 113;
const ID_STORAGE: usize = 108;
const TIMER: usize = 1;

pub fn message(text: &str, error: bool) {
    let style = if error {
        MB_ICONERROR
    } else {
        MB_ICONINFORMATION
    };
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(text).as_ptr(),
            wide("SizeShelf").as_ptr(),
            MB_OK | style,
        )
    };
}

pub fn settings(store: Store, lang: Language, path: Option<PathBuf>) -> Result<u8, String> {
    window(store, lang, Mode::Settings(path))
}

pub fn single(store: Store, lang: Language, path: PathBuf, view: bool) -> Result<u8, String> {
    let path = absolute(&path)?;
    window(store, lang, Mode::Single { path, view })
}

enum Mode {
    Settings(Option<PathBuf>),
    Single { path: PathBuf, view: bool },
}

struct Job {
    path: PathBuf,
    requested: Instant,
    cancel: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
    result: Receiver<Outcome>,
}

struct Controls {
    prefs: [HWND; 7],
    storage_label: HWND,
    storage_path: HWND,
    storage_button: HWND,
    path_label: HWND,
    path: HWND,
    browse: HWND,
    add: HWND,
    list: HWND,
    interval_label: HWND,
    interval: HWND,
    remove: HWND,
    scan: HWND,
    stop: HWND,
    progress: HWND,
    status: HWND,
}

struct App {
    hwnd: HWND,
    module: HINSTANCE,
    store: Store,
    lang: Language,
    mode: Mode,
    controls: Option<Controls>,
    snapshot_ready: u32,
    font: HFONT,
    dpi: i32,
    roots: Vec<Root>,
    job: Option<Job>,
    closing: bool,
    exit_code: u8,
}

fn window(store: Store, lang: Language, mode: Mode) -> Result<u8, String> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let com_initialized = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) >= 0;
        let result = run_window(store, lang, mode);
        if com_initialized {
            CoUninitialize();
        }
        result
    }
}

unsafe fn run_window(store: Store, lang: Language, mode: Mode) -> Result<u8, String> {
    let common = INITCOMMONCONTROLSEX {
        dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_LISTVIEW_CLASSES | ICC_PROGRESS_CLASS,
    };
    if InitCommonControlsEx(&common) == 0 {
        return Err(last_error());
    }
    let module = GetModuleHandleW(null());
    let class_name = wide("SizeShelf.MainWindow");
    let title = wide(match &mode {
        Mode::Settings(_) => lang.text("SizeShelf · Settings", "SizeShelf · Ustawienia"),
        Mode::Single { view: true, .. } => lang.text(
            "SizeShelf · Measure Explorer view",
            "SizeShelf · Pomiar widoku Eksploratora",
        ),
        Mode::Single { .. } => {
            lang.text("SizeShelf · Measure folder", "SizeShelf · Pomiar folderu")
        }
    });
    let icon = LoadIconW(module, 101 as *const u16);
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: module,
        hIcon: icon,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hbrBackground: (COLOR_BTNFACE + 1) as HBRUSH,
        lpszClassName: class_name.as_ptr(),
        ..zeroed()
    };
    if RegisterClassW(&class) == 0 {
        return Err(last_error());
    }
    let (width, height) = match &mode {
        Mode::Settings(_) => (860, 666),
        Mode::Single { .. } => (665, 275),
    };
    let app = Box::new(RefCell::new(App {
        hwnd: null_mut(),
        module,
        store,
        lang,
        mode,
        controls: None,
        snapshot_ready: RegisterWindowMessageW(wide(measure::SNAPSHOT_READY).as_ptr()),
        font: null_mut(),
        dpi: 96,
        roots: Vec::new(),
        job: None,
        closing: false,
        exit_code: 0,
    }));
    let scale = GetDpiForSystem().max(96) as i32;
    let hwnd = CreateWindowExW(
        WS_EX_CONTROLPARENT,
        class_name.as_ptr(),
        title.as_ptr(),
        WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        scale * width / 96,
        scale * height / 96,
        null_mut(),
        null_mut(),
        module,
        (&*app as *const RefCell<App>).cast(),
    );
    if hwnd.is_null() {
        return Err(last_error());
    }
    if let Err(error) = app.borrow_mut().initialize() {
        DestroyWindow(hwnd);
        return Err(error);
    }
    ShowWindow(hwnd, SW_SHOWNORMAL);
    UpdateWindow(hwnd);
    let mut message = MSG::default();
    loop {
        match GetMessageW(&mut message, null_mut(), 0, 0) {
            -1 => {
                DestroyWindow(hwnd);
                return Err(last_error());
            }
            0 => return Ok(app.borrow().exit_code),
            _ => {
                if message.message == WM_KEYDOWN && message.wParam == VK_RETURN as usize {
                    let mut state = app.borrow_mut();
                    if state.is_settings()
                        && state.job.is_none()
                        && message.hwnd == state.fields().path
                    {
                        state.add_root();
                        continue;
                    }
                }
                if IsDialogMessageW(hwnd, &message) == 0 {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_NCCREATE => {
            let creation = &*(lparam as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, creation.lpCreateParams as isize);
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER);
            PostQuitMessage(0);
            return 0;
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        }
        _ => {}
    }
    let raw = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<App>;
    if let Some(state) = raw.as_ref() {
        if let Ok(mut app) = state.try_borrow_mut() {
            if app.handle(hwnd, message, wparam, lparam) {
                return 0;
            }
        }
    }
    DefWindowProcW(hwnd, message, wparam, lparam)
}

impl App {
    unsafe fn handle(&mut self, hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
        match message {
            WM_CREATE => {
                self.hwnd = hwnd;
                self.dpi = GetDpiForWindow(hwnd).max(96) as i32;
                return false;
            }
            WM_GETMINMAXINFO => {
                let info = &mut *(lparam as *mut MINMAXINFO);
                let (width, height) = if self.is_settings() {
                    (765, 536)
                } else {
                    (495, 250)
                };
                info.ptMinTrackSize.x = self.px(width);
                info.ptMinTrackSize.y = self.px(height);
            }
            WM_SIZE => self.layout(),
            WM_DPICHANGED => {
                self.dpi = (wparam & 0xFFFF) as i32;
                self.set_font();
                let bounds = &*(lparam as *const RECT);
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    bounds.left,
                    bounds.top,
                    bounds.right - bounds.left,
                    bounds.bottom - bounds.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                self.layout();
            }
            WM_COMMAND => self.command(wparam & 0xFFFF, (wparam >> 16) as u32 & 0xFFFF),
            WM_NOTIFY => {
                let info = &*(lparam as *const NMHDR);
                if info.idFrom == ID_LIST && info.code == LVN_ITEMCHANGED && self.job.is_none() {
                    self.selection();
                }
            }
            WM_ACTIVATE
                if wparam & 0xFFFF != WA_INACTIVE as usize
                    && self.is_settings()
                    && self.job.is_none() =>
            {
                self.reload(self.selected_path());
                return false;
            }
            id if id != 0
                && id == self.snapshot_ready
                && self.is_settings()
                && self.job.is_none() =>
            {
                self.reload(self.selected_path());
            }
            WM_TIMER if wparam == TIMER => self.tick(),
            WM_CLOSE => self.close(),
            _ => return false,
        }
        true
    }

    fn is_settings(&self) -> bool {
        matches!(&self.mode, Mode::Settings(_))
    }

    fn px(&self, value: i32) -> i32 {
        (value * self.dpi + 48) / 96
    }

    unsafe fn initialize(&mut self) -> Result<(), String> {
        let static_text = |label| self.control("STATIC", label, 0, 0, 0);
        let button =
            |label, id| self.control("BUTTON", label, WS_TABSTOP | BS_PUSHBUTTON as u32, 0, id);
        let lang = self.lang;
        let is_settings = self.is_settings();
        let mut controls = Controls {
            prefs: [null_mut(); 7],
            storage_label: null_mut(),
            storage_path: null_mut(),
            storage_button: null_mut(),
            path_label: static_text(lang.text("Folder", "Folder")),
            path: self.control(
                "EDIT",
                "",
                ES_AUTOHSCROLL as u32
                    | WS_TABSTOP
                    | if is_settings { 0 } else { ES_READONLY as u32 },
                WS_EX_CLIENTEDGE,
                ID_PATH,
            ),
            browse: null_mut(),
            add: null_mut(),
            list: null_mut(),
            interval_label: null_mut(),
            interval: null_mut(),
            remove: null_mut(),
            scan: null_mut(),
            stop: null_mut(),
            progress: null_mut(),
            status: null_mut(),
        };
        if is_settings {
            let combo = |id, labels: &[&str]| {
                let hwnd = self.control(
                    "COMBOBOX",
                    "",
                    CBS_DROPDOWNLIST as u32 | WS_TABSTOP | WS_VSCROLL,
                    0,
                    id,
                );
                for label in labels {
                    SendMessageW(hwnd, CB_ADDSTRING, 0, wide(label).as_ptr() as isize);
                }
                hwnd
            };
            controls.prefs = [
                static_text(lang.text("Language", "Język")),
                combo(
                    LANGUAGE,
                    &[
                        lang.text("System default", "Systemowy"),
                        "Polski",
                        "English",
                    ],
                ),
                static_text(lang.text("Display", "Wyświetlanie")),
                combo(
                    DISPLAY,
                    &[
                        lang.text("Popup", "Okno podręczne"),
                        lang.text("Explorer column", "Kolumna Eksploratora"),
                    ],
                ),
                static_text(lang.text("Refresh", "Odświeżanie")),
                combo(
                    FREQUENCY,
                    &[
                        lang.text("Manual", "Ręcznie"),
                        lang.text("Every 24 hours", "Co 24 godziny"),
                        lang.text("Every 72 hours", "Co 72 godziny"),
                        lang.text("Every 7 days", "Co 7 dni"),
                    ],
                ),
                self.control(
                    "BUTTON",
                    lang.text("Start with Windows", "Uruchom z Windows"),
                    BS_AUTOCHECKBOX as u32 | WS_TABSTOP,
                    0,
                    STARTUP,
                ),
            ];
            if controls.prefs.iter().any(|h| h.is_null()) {
                return Err(last_error());
            }
            controls.storage_label = static_text(lang.text("Index database", "Baza indeksu"));
            controls.storage_path = self.control(
                "EDIT",
                "",
                ES_READONLY as u32 | WS_TABSTOP | ES_AUTOHSCROLL as u32,
                WS_EX_CLIENTEDGE,
                0,
            );
            controls.storage_button = button(lang.text("Change…", "Zmień…"), ID_STORAGE);
            controls.browse = button(lang.text("Browse…", "Przeglądaj…"), ID_BROWSE);
            controls.add = button(lang.text("Add", "Dodaj"), ID_ADD);
            controls.list = self.control(
                "SysListView32",
                "",
                WS_TABSTOP | LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS | LVS_NOSORTHEADER,
                WS_EX_CLIENTEDGE,
                ID_LIST,
            );
            SendMessageW(
                controls.list,
                LVM_SETEXTENDEDLISTVIEWSTYLE,
                0,
                (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_LABELTIP) as isize,
            );
            for (index, label) in [
                lang.text("Folder", "Folder"),
                lang.text("Schedule", "Harmonogram"),
                lang.text("Size", "Rozmiar"),
                lang.text("Last measured", "Ostatni pomiar"),
                lang.text("Result", "Wynik"),
            ]
            .iter()
            .enumerate()
            {
                let mut label = wide(label);
                let column = LVCOLUMNW {
                    mask: LVCF_TEXT | LVCF_WIDTH,
                    cx: 100,
                    pszText: label.as_mut_ptr(),
                    ..zeroed()
                };
                SendMessageW(
                    controls.list,
                    LVM_INSERTCOLUMNW,
                    index,
                    (&column as *const LVCOLUMNW) as isize,
                );
            }
            controls.interval_label = static_text(lang.text("Schedule", "Harmonogram"));
            controls.interval = self.control(
                "COMBOBOX",
                "",
                CBS_DROPDOWNLIST as u32 | WS_TABSTOP | WS_VSCROLL,
                0,
                ID_INTERVAL,
            );
            for interval in Interval::ALL {
                SendMessageW(
                    controls.interval,
                    CB_ADDSTRING,
                    0,
                    wide(lang.interval(interval)).as_ptr() as isize,
                );
            }
            controls.remove = button(lang.text("Remove", "Usuń"), ID_REMOVE);
            controls.scan = button(lang.text("Measure now", "Zmierz teraz"), ID_SCAN);
            if [
                controls.storage_label,
                controls.storage_path,
                controls.storage_button,
                controls.browse,
                controls.add,
                controls.list,
                controls.interval_label,
                controls.interval,
                controls.remove,
                controls.scan,
            ]
            .iter()
            .any(|control| control.is_null())
            {
                return Err(lang
                    .text(
                        "Could not create the settings controls.",
                        "Nie można utworzyć kontrolek ustawień.",
                    )
                    .to_owned());
            }
        }
        controls.stop = button(lang.text("Cancel", "Anuluj"), ID_STOP);
        controls.progress = self.control("msctls_progress32", "", PBS_MARQUEE, 0, 0);
        controls.status = self.control(
            "EDIT",
            "",
            ES_MULTILINE as u32
                | ES_READONLY as u32
                | ES_AUTOVSCROLL as u32
                | WS_VSCROLL
                | WS_TABSTOP,
            WS_EX_CLIENTEDGE,
            0,
        );
        if [
            controls.path_label,
            controls.path,
            controls.stop,
            controls.progress,
            controls.status,
        ]
        .iter()
        .any(|control| control.is_null())
        {
            return Err(lang
                .text(
                    "Could not create the measurement controls.",
                    "Nie można utworzyć kontrolek pomiaru.",
                )
                .to_owned());
        }
        SendMessageW(controls.path, EM_SETLIMITTEXT, 32767, 0);
        self.controls = Some(controls);
        self.set_font();
        self.layout();
        match &self.mode {
            Mode::Settings(path) => {
                if let Some(path) = path {
                    set_text(self.fields().path, path.as_os_str());
                }
                self.reload(None);
                SetFocus(self.fields().path);
            }
            Mode::Single { path, .. } => {
                let path = path.clone();
                set_text(self.fields().path, path.as_os_str());
                self.start(path);
                SetFocus(self.fields().stop);
            }
        }
        Ok(())
    }

    fn fields(&self) -> &Controls {
        self.controls.as_ref().expect("controls created")
    }

    unsafe fn control(
        &self,
        class: &str,
        label: &str,
        style: u32,
        extended: u32,
        id: usize,
    ) -> HWND {
        CreateWindowExW(
            extended,
            wide(class).as_ptr(),
            wide(label).as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            0,
            0,
            0,
            0,
            self.hwnd,
            id as HMENU,
            self.module,
            null(),
        )
    }

    unsafe fn set_font(&mut self) {
        let Some(fields) = &self.controls else { return };
        let font = CreateFontW(
            -self.px(16),
            0,
            0,
            0,
            FW_NORMAL as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            wide("Segoe UI").as_ptr(),
        );
        if font.is_null() {
            return;
        }
        for field in fields.prefs {
            if !field.is_null() {
                SendMessageW(field, WM_SETFONT, font as usize, 1);
            }
        }
        for field in [
            fields.storage_label,
            fields.storage_path,
            fields.storage_button,
            fields.path_label,
            fields.path,
            fields.browse,
            fields.add,
            fields.list,
            fields.interval_label,
            fields.interval,
            fields.remove,
            fields.scan,
            fields.stop,
            fields.progress,
            fields.status,
        ] {
            if !field.is_null() {
                SendMessageW(field, WM_SETFONT, font as usize, 1);
            }
        }
        if !self.font.is_null() {
            DeleteObject(self.font);
        }
        self.font = font;
    }

    unsafe fn layout(&self) {
        let Some(fields) = &self.controls else { return };
        let mut rect = RECT::default();
        GetClientRect(self.hwnd, &mut rect);
        let margin = self.px(18);
        let gap = self.px(8);
        let box_height = self.px(28);
        let right = rect.right - margin;
        let footer = rect.bottom - margin;
        let move_to = |handle, left, top, width: i32, height: i32| {
            MoveWindow(handle, left, top, width.max(0), height.max(0), 1)
        };
        let top = if self.is_settings() {
            let col = (right - margin + gap) / 4;
            for i in 0..3 {
                let x = margin + i as i32 * col;
                move_to(fields.prefs[2 * i], x, margin, col - gap, self.px(22));
                move_to(
                    fields.prefs[2 * i + 1],
                    x,
                    margin + self.px(24),
                    col - gap,
                    self.px(160),
                );
            }
            move_to(
                fields.prefs[6],
                margin + 3 * col,
                margin + self.px(22),
                col - gap,
                box_height,
            );
            let line = margin + self.px(72);
            let label = self.px(125);
            let button = self.px(108);
            move_to(
                fields.storage_label,
                margin,
                line + self.px(4),
                label,
                box_height,
            );
            move_to(
                fields.storage_path,
                margin + label,
                line,
                right - button - gap - margin - label,
                box_height,
            );
            move_to(
                fields.storage_button,
                right - button,
                line,
                button,
                box_height,
            );
            line + self.px(46)
        } else {
            margin
        };
        let label_width = self.px(53);
        move_to(
            fields.path_label,
            margin,
            top + self.px(4),
            label_width,
            box_height,
        );
        let path_left = margin + label_width;
        if self.is_settings() {
            let add_width = self.px(76);
            let browse_width = self.px(108);
            let browse_left = right - add_width - gap - browse_width;
            move_to(
                fields.path,
                path_left,
                top,
                browse_left - gap - path_left,
                box_height,
            );
            move_to(fields.browse, browse_left, top, browse_width, box_height);
            move_to(fields.add, right - add_width, top, add_width, box_height);

            let status_top = footer - self.px(68);
            let action_top = status_top - self.px(17) - gap - box_height;
            let list_top = top + box_height + self.px(14);
            let list_width = right - margin;
            move_to(
                fields.list,
                margin,
                list_top,
                list_width,
                action_top - self.px(12) - list_top,
            );
            let col_width = [
                list_width - self.px(489),
                self.px(115),
                self.px(95),
                self.px(158),
                self.px(96),
            ];
            for (index, width) in col_width.into_iter().enumerate() {
                SendMessageW(
                    fields.list,
                    LVM_SETCOLUMNWIDTH,
                    index,
                    width.max(self.px(80)) as isize,
                );
            }

            let interval_label = self.px(100);
            let stop_width = self.px(102);
            let scan_width = self.px(115);
            let remove_width = self.px(85);
            move_to(
                fields.interval_label,
                margin,
                action_top + self.px(4),
                interval_label,
                box_height,
            );
            move_to(
                fields.interval,
                margin + interval_label,
                action_top,
                self.px(145),
                self.px(156),
            );
            move_to(
                fields.stop,
                right - stop_width,
                action_top,
                stop_width,
                box_height,
            );
            move_to(
                fields.scan,
                right - stop_width - gap - scan_width,
                action_top,
                scan_width,
                box_height,
            );
            move_to(
                fields.remove,
                right - stop_width - scan_width - remove_width - 2 * gap,
                action_top,
                remove_width,
                box_height,
            );
            move_to(
                fields.progress,
                margin,
                status_top - self.px(17),
                list_width,
                self.px(9),
            );
            move_to(
                fields.status,
                margin,
                status_top,
                list_width,
                footer - status_top,
            );
        } else {
            move_to(
                fields.path,
                path_left,
                margin,
                right - path_left,
                box_height,
            );
            let stop_top = footer - box_height;
            let progress_top = margin + box_height + self.px(16);
            let status_top = progress_top + self.px(21);
            move_to(
                fields.progress,
                margin,
                progress_top,
                right - margin,
                self.px(11),
            );
            move_to(
                fields.status,
                margin,
                status_top,
                right - margin,
                stop_top - gap - status_top,
            );
            move_to(
                fields.stop,
                right - self.px(105),
                stop_top,
                self.px(105),
                box_height,
            );
        }
    }

    unsafe fn command(&mut self, id: usize, event: u32) {
        if self.controls.is_none() {
            return;
        }
        if id == IDCANCEL as usize {
            self.close();
            return;
        }
        if id == ID_STOP && event == BN_CLICKED {
            if self.job.is_some() {
                self.cancel();
            } else if !self.is_settings() {
                self.close();
            }
            return;
        }
        if !self.is_settings() || self.job.is_some() {
            return;
        }
        match (id, event) {
            (LANGUAGE..=FREQUENCY, CBN_SELCHANGE) | (STARTUP, BN_CLICKED) => {
                let prefs = self.fields().prefs;
                let result = if id == STARTUP {
                    preferences::set_startup(SendMessageW(prefs[6], BM_GETCHECK, 0, 0) != 0)
                } else {
                    let i = id - LANGUAGE;
                    let n = SendMessageW(prefs[2 * i + 1], CB_GETCURSEL, 0, 0) as u32;
                    [OptionKey::Language, OptionKey::Display, OptionKey::Interval][i].save(n)
                };
                if let Err(e) = result {
                    self.reload(self.selected_path());
                    self.report("SizeShelf", &e.to_string());
                    return;
                }
                let message = RegisterWindowMessageW(wide("SizeShelf.Preferences.v1").as_ptr());
                if message != 0 {
                    PostMessageW(HWND_BROADCAST, message, 0, 0);
                }
                if id == LANGUAGE {
                    if let Ok(exe) = std::env::current_exe() {
                        if std::process::Command::new(exe)
                            .arg("--settings")
                            .spawn()
                            .is_ok()
                        {
                            self.close();
                        }
                    }
                }
            }
            (ID_STORAGE, BN_CLICKED) => {
                if let Some(path) = self.browse(true) {
                    match self.store.relocate(Path::new(&path)) {
                        Ok(cleaned) => {
                            self.reload(self.selected_path());
                            self.status(if cleaned {
                                self.lang.text("Index location saved.", "Zapisano lokalizację indeksu.")
                            } else {
                                self.lang.text("Index moved. The old copy is still in use and could not be removed.", "Przeniesiono indeks. Poprzednia kopia jest w użyciu i nie można jej usunąć.")
                            });
                        }
                        Err(e) => self.report(
                            self.lang.text(
                                "Could not move the index.",
                                "Nie udało się przenieść indeksu.",
                            ),
                            &e,
                        ),
                    }
                }
            }
            (ID_BROWSE, BN_CLICKED) => {
                if let Some(path) = self.browse(false) {
                    set_text(self.fields().path, path);
                }
            }
            (ID_ADD, BN_CLICKED) => self.add_root(),
            (ID_REMOVE, BN_CLICKED) => {
                if let Some(path) = self.selected_path() {
                    let result = self.store.edit(|roots| {
                        let before = roots.len();
                        roots.retain(|root| !same_path(&root.path, &path));
                        before != roots.len()
                    });
                    self.accept_roots(result, None);
                }
            }
            (ID_SCAN, BN_CLICKED) => {
                if let Some(path) = self.selected_path() {
                    self.start(path);
                }
            }
            (ID_INTERVAL, CBN_SELCHANGE) => {
                let index = SendMessageW(self.fields().interval, CB_GETCURSEL, 0, 0) as usize;
                if let (Some(path), Some(interval)) =
                    (self.selected_path(), Interval::ALL.get(index).copied())
                {
                    let result = self.store.edit(|roots| {
                        if let Some(root) =
                            roots.iter_mut().find(|root| same_path(&root.path, &path))
                        {
                            let changed = root.interval != interval;
                            root.interval = interval;
                            return changed;
                        }
                        false
                    });
                    self.accept_roots(result, Some(path));
                }
            }
            _ => {}
        }
    }

    unsafe fn browse(&self, storage: bool) -> Option<OsString> {
        let title = wide(if storage {
            self.lang.text(
                "Move sizes.db to a local folder",
                "Przenieś plik sizes.db do folderu lokalnego",
            )
        } else {
            self.lang
                .text("Select a folder to measure", "Wybierz folder do pomiaru")
        });
        let mut display = [0; 260];
        let info = BROWSEINFOW {
            hwndOwner: self.hwnd,
            pszDisplayName: display.as_mut_ptr(),
            lpszTitle: title.as_ptr(),
            ulFlags: BIF_NEWDIALOGSTYLE | BIF_RETURNONLYFSDIRS,
            ..zeroed()
        };
        let item = SHBrowseForFolderW(&info);
        if item.is_null() {
            return None;
        }
        let mut path = vec![0; 32768];
        let found =
            SHGetPathFromIDListEx(item, path.as_mut_ptr(), path.len() as u32, GPFIDL_DEFAULT);
        CoTaskMemFree(item.cast());
        if found == 0 {
            return None;
        }
        let end = path.iter().position(|&unit| unit == 0)?;
        Some(OsString::from_wide(&path[..end]))
    }

    unsafe fn add_root(&mut self) {
        let input = get_text(self.fields().path);
        let text = input
            .to_str()
            .map(|text| OsStr::new(text.trim().trim_matches('"')))
            .unwrap_or(&input);
        if text.is_empty() {
            self.status(self.lang.text(
                "Enter a folder path or choose Browse.",
                "Wpisz ścieżkę folderu lub wybierz Przeglądaj.",
            ));
            return;
        }
        let result = absolute(Path::new(text)).and_then(|path| {
            let metadata = std::fs::metadata(&path).map_err(|error| error.to_string())?;
            if !metadata.is_dir() {
                return Err(self
                    .lang
                    .text("Select a folder.", "Wybierz folder.")
                    .to_owned());
            }
            Ok(path)
        });
        match result {
            Ok(path) => {
                let result = self.store.edit(|roots| {
                    if roots.iter().any(|root| same_path(&root.path, &path)) {
                        return false;
                    }
                    roots.push(Root::new(path.clone()));
                    true
                });
                if result.is_ok() {
                    set_text(self.fields().path, "");
                }
                self.accept_roots(result, Some(path));
            }
            Err(error) => self.report(
                self.lang
                    .text("Could not add folder.", "Nie można dodać folderu."),
                &error,
            ),
        }
    }

    unsafe fn reload(&mut self, selected: Option<PathBuf>) {
        if self.controls.is_some() {
            let prefs = self.fields().prefs;
            for (i, key) in [OptionKey::Language, OptionKey::Display, OptionKey::Interval]
                .iter()
                .enumerate()
            {
                SendMessageW(prefs[2 * i + 1], CB_SETCURSEL, key.read() as usize, 0);
            }
            SendMessageW(
                prefs[6],
                BM_SETCHECK,
                usize::from(preferences::startup()),
                0,
            );
            match self.store.db() {
                Ok(db) => set_text(self.fields().storage_path, db),
                Err(e) => set_text(self.fields().storage_path, e),
            }
            self.accept_roots(self.store.load(), selected);
        }
    }

    unsafe fn accept_roots(
        &mut self,
        result: Result<Vec<Root>, String>,
        selected: Option<PathBuf>,
    ) {
        match result {
            Ok(roots) => {
                self.roots = roots;
                self.populate(selected.as_deref());
            }
            Err(error) => {
                self.selection();
                self.report(
                    self.lang.text(
                        "Could not load or save settings.",
                        "Nie można odczytać lub zapisać ustawień.",
                    ),
                    &error,
                );
            }
        }
    }

    unsafe fn populate(&self, selected: Option<&Path>) {
        let list = self.fields().list;
        let database = self.store.db();
        SendMessageW(list, WM_SETREDRAW, 0, 0);
        SendMessageW(list, LVM_DELETEALLITEMS, 0, 0);
        let mut selected_index = 0;
        for (index, root) in self.roots.iter().enumerate() {
            if selected.is_some_and(|path| same_path(path, &root.path)) {
                selected_index = index;
            }
            let summary = database
                .as_ref()
                .map_err(Clone::clone)
                .and_then(|db| sizeshelf_engine::lookup(db, &root.path));
            let (size, measured) = match &summary {
                Ok(Some(entry)) => (
                    self.lang.bytes(entry.bytes),
                    date_time(entry.measured).unwrap_or_else(|| "—".to_owned()),
                ),
                _ => ("—".to_owned(), "—".to_owned()),
            };
            let result = if root.last_error.is_some() || summary.is_err() {
                self.lang.text("Error", "Błąd")
            } else if matches!(summary, Ok(Some(_))) {
                self.lang.text("Measured", "Zmierzono")
            } else {
                "—"
            };
            let mut path = wide(root.path.as_os_str());
            let mut item = LVITEMW {
                mask: LVIF_TEXT,
                iItem: index as i32,
                pszText: path.as_mut_ptr(),
                ..zeroed()
            };
            SendMessageW(list, LVM_INSERTITEMW, 0, (&item as *const LVITEMW) as isize);
            for (subitem, text) in [self.lang.interval(root.interval), &size, &measured, result]
                .into_iter()
                .enumerate()
            {
                let mut text = wide(text);
                item.iSubItem = (subitem + 1) as i32;
                item.pszText = text.as_mut_ptr();
                SendMessageW(
                    list,
                    LVM_SETITEMTEXTW,
                    index,
                    (&item as *const LVITEMW) as isize,
                );
            }
        }
        if !self.roots.is_empty() {
            let item = LVITEMW {
                state: LVIS_SELECTED | LVIS_FOCUSED,
                stateMask: LVIS_SELECTED | LVIS_FOCUSED,
                ..zeroed()
            };
            SendMessageW(
                list,
                LVM_SETITEMSTATE,
                selected_index,
                (&item as *const LVITEMW) as isize,
            );
            SendMessageW(list, LVM_ENSUREVISIBLE, selected_index, 0);
        }
        SendMessageW(list, WM_SETREDRAW, 1, 0);
        InvalidateRect(list, null(), 1);
        self.selection();
    }

    unsafe fn selected_root(&self) -> Option<&Root> {
        let list = self.controls.as_ref()?.list;
        let index = SendMessageW(list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
        self.roots.get(index as usize)
    }

    unsafe fn selected_path(&self) -> Option<PathBuf> {
        self.selected_root().map(|root| root.path.clone())
    }

    unsafe fn selection(&self) {
        if let Some(root) = self.selected_root() {
            let index = Interval::ALL
                .iter()
                .position(|&interval| interval == root.interval)
                .unwrap_or(0);
            SendMessageW(self.fields().interval, CB_SETCURSEL, index, 0);
            if let Some(error) = &root.last_error {
                let mut heading = self
                    .lang
                    .text(
                        "Last measurement attempt failed.",
                        "Ostatnia próba pomiaru nie powiodła się.",
                    )
                    .to_owned();
                if let Some(date) = root.last_attempt.and_then(date_time) {
                    heading.push_str(&format!("  {date}"));
                }
                self.report(&heading, error);
            } else {
                match self
                    .store
                    .db()
                    .and_then(|db| sizeshelf_engine::lookup(&db, &root.path))
                {
                    Ok(Some(entry)) => self.status(&self.measured(&entry)),
                    Ok(None) => self.status(self.lang.text(
                        "Select Measure now to measure the selected folder and its subfolders.",
                        "Wybierz Zmierz teraz, aby zmierzyć wybrany folder i jego podfoldery.",
                    )),
                    Err(error) => self.report(
                        self.lang.text(
                            "Could not read the last measurement.",
                            "Nie można odczytać ostatniego pomiaru.",
                        ),
                        &error,
                    ),
                }
            }
        } else {
            SendMessageW(self.fields().interval, CB_SETCURSEL, usize::MAX, 0);
            self.status(self.lang.text(
                "SizeShelf follows File Explorer automatically. Add a folder here only for a separate schedule.",
                "SizeShelf działa automatycznie przy Eksploratorze. Tutaj możesz ustawić osobny harmonogram.",
            ));
        }
        self.update_buttons();
    }

    unsafe fn update_buttons(&self) {
        let controls = self.fields();
        let running = self.job.is_some();
        let stopping = self
            .job
            .as_ref()
            .is_some_and(|job| job.cancel.load(Ordering::Acquire));
        ShowWindow(controls.progress, if running { SW_SHOW } else { SW_HIDE });
        SendMessageW(controls.progress, PBM_SETMARQUEE, usize::from(running), 35);
        if self.is_settings() {
            for h in controls.prefs {
                EnableWindow(h, i32::from(!running));
            }
            let selected = self.selected_root().is_some();
            for button in [
                controls.storage_button,
                controls.path,
                controls.browse,
                controls.add,
                controls.list,
            ] {
                EnableWindow(button, i32::from(!running));
            }
            for button in [controls.interval, controls.remove, controls.scan] {
                EnableWindow(button, i32::from(selected && !running));
            }
            EnableWindow(controls.stop, i32::from(running && !stopping));
        } else {
            EnableWindow(controls.stop, i32::from(!stopping));
        }
        set_text(
            controls.stop,
            match (running, self.is_settings()) {
                (false, false) => self.lang.text("Close", "Zamknij"),
                _ => self.lang.text("Cancel", "Anuluj"),
            },
        );
    }

    unsafe fn start(&mut self, path: PathBuf) {
        if SetTimer(self.hwnd, TIMER, 150, None) == 0 {
            self.failed_to_start(&last_error());
            return;
        }
        let (send, result) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker_active = Arc::clone(&active);
        let worker_path = path.clone();
        let store = self.store.clone();
        match std::thread::Builder::new()
            .name("SizeShelf measurement".to_owned())
            .spawn(move || {
                let result = measure::run(&store, &worker_path, &worker_cancel, &worker_active);
                let _ = send.send(result);
            }) {
            Ok(_) => {
                self.job = Some(Job {
                    path,
                    requested: Instant::now(),
                    cancel,
                    active,
                    result,
                });
                self.update_buttons();
                SetFocus(self.fields().stop);
                self.tick();
            }
            Err(error) => {
                KillTimer(self.hwnd, TIMER);
                self.failed_to_start(&error.to_string());
            }
        }
    }

    unsafe fn failed_to_start(&mut self, error: &str) {
        self.exit_code = 1;
        self.update_buttons();
        self.report(
            self.lang.text(
                "Could not start measurement.",
                "Nie można rozpocząć pomiaru.",
            ),
            error,
        );
    }

    unsafe fn tick(&mut self) {
        let Some(job) = &self.job else { return };
        let outcome = match job.result.try_recv() {
            Ok(outcome) => outcome,
            Err(TryRecvError::Disconnected) => Outcome::Failed(
                self.lang
                    .text(
                        "The measurement ended unexpectedly.",
                        "Pomiar zakończył się niespodziewanie.",
                    )
                    .to_owned(),
            ),
            Err(TryRecvError::Empty) => {
                let elapsed = job.requested.elapsed().as_secs();
                let text = if job.cancel.load(Ordering::Acquire) {
                    self.lang
                        .text("Cancelling measurement…", "Anulowanie pomiaru…")
                } else if job.active.load(Ordering::Acquire) {
                    self.lang.text(
                        "Measuring folder and subfolders…",
                        "Pomiar folderu i podfolderów…",
                    )
                } else {
                    self.lang.text(
                        "Waiting for the measurement worker…",
                        "Oczekiwanie na rozpoczęcie pomiaru…",
                    )
                };
                self.status(&format!(
                    "{text}  {:02}:{:02}\n{}",
                    elapsed / 60,
                    elapsed % 60,
                    job.path.display()
                ));
                return;
            }
        };
        KillTimer(self.hwnd, TIMER);
        let path = self.job.take().map(|job| job.path);
        if self.is_settings() {
            self.reload(path);
        }
        self.update_buttons();
        match outcome {
            Outcome::Complete(entry, warning) => {
                self.exit_code = 0;
                let text = self.measured(&entry);
                if let Some(error) = warning {
                    let warning = self
                        .lang
                        .text("Could not save settings.", "Nie można zapisać ustawień.");
                    self.report(&format!("{text}\n{warning}"), &error);
                } else {
                    self.status(&text);
                }
            }
            Outcome::Cancelled => {
                self.exit_code = 2;
                self.status(
                    self.lang
                        .text("Measurement cancelled.", "Pomiar anulowano."),
                );
            }
            Outcome::Failed(error) => {
                self.exit_code = 1;
                self.report(
                    self.lang
                        .text("Measurement failed.", "Pomiar nie powiódł się."),
                    &error,
                );
            }
        }
        if self.closing {
            self.close();
        } else if self.is_settings() {
            SetFocus(self.fields().scan);
        } else {
            SetFocus(self.fields().stop);
        }
    }

    fn measured(&self, entry: &sizeshelf_engine::Entry) -> String {
        let label = self.lang.text("Measured", "Zmierzono");
        let count = self.lang.text("File count", "Liczba plików");
        format!(
            "{label}  {}    ({count}  {})",
            self.lang.bytes(entry.bytes),
            entry.files
        )
    }

    unsafe fn cancel(&self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
            self.update_buttons();
            self.status(
                self.lang
                    .text("Cancelling measurement…", "Anulowanie pomiaru…"),
            );
        }
    }

    unsafe fn close(&mut self) {
        if self.job.is_some() {
            self.closing = true;
            self.cancel();
        } else {
            DestroyWindow(self.hwnd);
        }
    }

    unsafe fn report(&self, heading: &str, detail: &str) {
        self.status(&format!("{heading}\n{detail}"));
    }

    unsafe fn status(&self, text: &str) {
        let window = self.fields().status;
        let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
        if get_text(window) != OsStr::new(&text) {
            set_text(window, text);
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Release);
        }
        if !self.font.is_null() {
            unsafe { DeleteObject(self.font) };
        }
    }
}

unsafe fn set_text(hwnd: HWND, text: impl AsRef<OsStr>) {
    SetWindowTextW(hwnd, wide(text).as_ptr());
}

unsafe fn get_text(hwnd: HWND) -> OsString {
    let length = GetWindowTextLengthW(hwnd);
    let mut buffer = vec![0; length as usize + 1];
    let count = GetWindowTextW(hwnd, buffer.as_mut_ptr(), length + 1);
    OsString::from_wide(&buffer[..count as usize])
}

fn last_error() -> String {
    io::Error::last_os_error().to_string()
}
