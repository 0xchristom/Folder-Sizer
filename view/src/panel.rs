use std::{
    cell::RefCell,
    cmp::Ordering,
    ffi::OsString,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr::{copy_nonoverlapping, null, null_mut},
    sync::atomic::{AtomicBool, Ordering::Relaxed},
};

use windows_sys::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::*,
        Globalization::{CompareStringEx, NORM_IGNORECASE, SORT_DIGITSASNUMBERS},
        Graphics::{
            Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS},
            Gdi::*,
        },
        Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::*,
            HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi, SystemParametersInfoForDpi},
            Input::KeyboardAndMouse::{SetFocus, VK_F5},
            Shell::{
                SHGetFileInfoW, SHFILEINFOW, SHGFI_SMALLICON, SHGFI_SYSICONINDEX,
                SHGFI_USEFILEATTRIBUTES,
            },
            WindowsAndMessaging::*,
        },
    },
};

const CLASS: PCWSTR = w!("SizeShelf.SidePanel.v3");
const STYLE: u32 = WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_CLIPCHILDREN;
const MIN_WIDTH: i32 = 190;
const MIN_HEIGHT: i32 = 78;
const DEFAULT_WIDTH: i32 = 245;
const APP_ICON: PCWSTR = 101 as PCWSTR;
const REFRESH: u32 = 100;
const SETTINGS: u32 = 101;
const LIST: usize = 103;
static DISMISSED: AtomicBool = AtomicBool::new(false);

pub fn reopen() {
    DISMISSED.store(false, Relaxed);
}

pub fn dismissed() -> bool {
    DISMISSED.load(Relaxed)
}

pub struct Row {
    pub name: OsString,
    pub bytes: Option<u64>,
    pub partial: bool,
    pub is_dir: bool,
}

struct DisplayRow {
    name: Vec<u16>,
    size: Vec<u16>,
    is_dir: bool,
    bytes: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sort {
    NameAsc,
    NameDesc,
    SizeAsc,
    SizeDesc,
}

impl Sort {
    fn compare(self, a: &DisplayRow, b: &DisplayRow) -> Ordering {
        let by_name = || {
            // Use the Windows user locale and compare embedded decimal digits numerically.
            let result = unsafe {
                CompareStringEx(
                    null(),
                    NORM_IGNORECASE | SORT_DIGITSASNUMBERS,
                    a.name.as_ptr(),
                    a.name.len() as i32,
                    b.name.as_ptr(),
                    b.name.len() as i32,
                    null(),
                    null(),
                    0,
                )
            };
            match result {
                1 => Ordering::Less,
                3 => Ordering::Greater,
                _ => a.name.cmp(&b.name),
            }
        };
        match self {
            Self::NameAsc => by_name(),
            Self::NameDesc => by_name().reverse(),
            Self::SizeAsc | Self::SizeDesc => match (a.bytes, b.bytes) {
                (Some(a_size), Some(b_size)) => {
                    let order = if self == Self::SizeDesc {
                        b_size.cmp(&a_size)
                    } else {
                        a_size.cmp(&b_size)
                    };
                    order.then_with(by_name)
                }
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => by_name(),
            },
        }
    }
}

fn size_text(bytes: Option<u64>, partial: bool, polish: bool) -> Vec<u16> {
    let Some(bytes) = bytes else {
        return "—".encode_utf16().collect();
    };
    let units = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut factor = 1u128;
    let mut unit = 0;
    let bytes = u128::from(bytes);
    while bytes >= factor * 1024 && unit < units.len() - 1 {
        unit += 1;
        factor *= 1024;
    }
    let measured = if unit == 0 {
        format!("{bytes} B")
    } else {
        let tenths = (bytes * 10 + factor / 2) / factor;
        let separator = if polish { ',' } else { '.' };
        format!("{}{separator}{} {}", tenths / 10, tenths % 10, units[unit])
    };
    let prefix = if partial { "≈ " } else { "" };
    format!("{prefix}{measured}").encode_utf16().collect()
}

struct Panel {
    hwnd: HWND,
    owner: HWND,
    path: PathBuf,
    rows: Vec<DisplayRow>,
    sort: Sort,
    list: HWND,
    font: HFONT,
    polish: bool,
    dir_image: i32,
    file_image: i32,
    sizing: bool,
    resized: bool,
    preferred_size: Option<(i32, i32)>,
    previous_frame: Option<(i32, i32, i32, i32)>,
    previous_height: i32,
}

impl Default for Panel {
    fn default() -> Self {
        Self {
            hwnd: null_mut(),
            owner: null_mut(),
            path: PathBuf::new(),
            rows: vec![],
            sort: Sort::SizeDesc,
            list: null_mut(),
            font: null_mut(),
            polish: false,
            dir_image: I_IMAGENONE,
            file_image: I_IMAGENONE,
            sizing: false,
            resized: false,
            preferred_size: None,
            previous_frame: None,
            previous_height: 0,
        }
    }
}

thread_local! {
    static PANEL: RefCell<Panel> = RefCell::new(Panel::default());
}

fn local(polish: bool, pl: PCWSTR, en: PCWSTR) -> PCWSTR {
    if polish {
        pl
    } else {
        en
    }
}

fn scale(value: i32, dpi: u32) -> i32 {
    (value * dpi as i32 + 48) / 96
}

unsafe fn dpi(hwnd: HWND) -> u32 {
    match GetDpiForWindow(hwnd) {
        0 => 96,
        dpi => dpi,
    }
}

unsafe fn create() -> HWND {
    let common = INITCOMMONCONTROLSEX {
        dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_LISTVIEW_CLASSES,
    };
    if InitCommonControlsEx(&common) == 0 {
        return null_mut();
    }

    let instance = GetModuleHandleW(null());
    let icon = LoadIconW(instance, APP_ICON);
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        lpszClassName: CLASS,
        hInstance: instance,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hIcon: icon,
        hbrBackground: (COLOR_WINDOW + 1) as HBRUSH,
        ..Default::default()
    };
    RegisterClassW(&class);
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_CONTROLPARENT,
        CLASS,
        w!("SizeShelf"),
        STYLE,
        0,
        0,
        0,
        0,
        null_mut(),
        null_mut(),
        instance,
        null(),
    );
    if !hwnd.is_null() && !icon.is_null() {
        SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, icon as LPARAM);
        SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, icon as LPARAM);
    }
    hwnd
}

unsafe fn create_list(hwnd: HWND) -> bool {
    let list = CreateWindowExW(
        0,
        WC_LISTVIEWW,
        w!(""),
        WS_CHILD
            | WS_VISIBLE
            | WS_TABSTOP
            | LVS_REPORT
            | LVS_OWNERDATA
            | LVS_SINGLESEL
            | LVS_SHOWSELALWAYS
            | LVS_SHAREIMAGELISTS,
        0,
        0,
        0,
        0,
        hwnd,
        LIST as HMENU,
        GetModuleHandleW(null()),
        null(),
    );
    if list.is_null() {
        return false;
    }
    let (polish, sort) = PANEL.with_borrow_mut(|panel| {
        panel.hwnd = hwnd;
        panel.list = list;
        (panel.polish, panel.sort)
    });
    let flags = LVS_EX_DOUBLEBUFFER | LVS_EX_FULLROWSELECT | LVS_EX_LABELTIP;
    SendMessageW(
        list,
        LVM_SETEXTENDEDLISTVIEWSTYLE,
        flags as usize,
        flags as isize,
    );
    SendMessageW(list, CCM_SETUNICODEFORMAT, 1, 0);
    set_columns(list, polish, true);
    attach_images(list);
    update_font(hwnd);
    set_header_sort(list, sort);
    true
}

unsafe fn set_columns(list: HWND, polish: bool, insert: bool) {
    for (index, (heading, format)) in [
        (local(polish, w!("Nazwa"), w!("Name")), LVCFMT_LEFT),
        (local(polish, w!("Rozmiar"), w!("Size")), LVCFMT_RIGHT),
    ]
    .into_iter()
    .enumerate()
    {
        let column = LVCOLUMNW {
            mask: if insert {
                LVCF_TEXT | LVCF_FMT
            } else {
                LVCF_TEXT
            },
            fmt: format,
            pszText: heading.cast_mut(),
            ..Default::default()
        };
        let message = if insert {
            LVM_INSERTCOLUMNW
        } else {
            LVM_SETCOLUMNW
        };
        SendMessageW(
            list,
            message,
            index,
            (&column as *const LVCOLUMNW) as LPARAM,
        );
    }
}

unsafe fn system_icon(path: PCWSTR, attributes: u32) -> (usize, i32) {
    let mut image = SHFILEINFOW::default();
    let list = SHGetFileInfoW(
        path,
        attributes,
        &mut image,
        std::mem::size_of::<SHFILEINFOW>() as u32,
        SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
    );
    (list, if list == 0 { I_IMAGENONE } else { image.iIcon })
}

unsafe fn attach_images(list: HWND) {
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
        return;
    }
    let (dir_list, dir_image) = system_icon(w!("folder"), FILE_ATTRIBUTE_DIRECTORY);
    let (file_list, file_image) = system_icon(w!("file"), FILE_ATTRIBUTE_NORMAL);
    CoUninitialize();
    let images = if dir_list != 0 { dir_list } else { file_list };
    if images != 0 {
        PANEL.with_borrow_mut(|panel| {
            panel.dir_image = dir_image;
            panel.file_image = file_image;
        });
        // The shell owns and shares this image list with other windows.
        SendMessageW(
            list,
            LVM_SETIMAGELIST,
            LVSIL_SMALL as usize,
            images as LPARAM,
        );
    }
}

unsafe fn update_font(hwnd: HWND) {
    let mut metrics = NONCLIENTMETRICSW {
        cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    let measured = SystemParametersInfoForDpi(
        SPI_GETNONCLIENTMETRICS,
        metrics.cbSize,
        (&mut metrics as *mut NONCLIENTMETRICSW).cast(),
        0,
        dpi(hwnd),
    ) != 0;
    let font = if measured {
        CreateFontIndirectW(&metrics.lfMessageFont)
    } else {
        null_mut()
    };
    let (list, previous) =
        PANEL.with_borrow_mut(|panel| (panel.list, std::mem::replace(&mut panel.font, font)));
    if !list.is_null() {
        let control_font = if font.is_null() {
            GetStockObject(DEFAULT_GUI_FONT)
        } else {
            font
        };
        SendMessageW(list, WM_SETFONT, control_font as usize, 1);
    }
    if !previous.is_null() {
        DeleteObject(previous);
    }
}

unsafe fn layout(hwnd: HWND) {
    let list = PANEL.with_borrow(|panel| panel.list);
    if list.is_null() {
        return;
    }
    let dpi = dpi(hwnd);
    let mut client = RECT::default();
    GetClientRect(hwnd, &mut client);
    MoveWindow(list, 0, 0, client.right, client.bottom, 1);
    let size_column = scale(83, dpi).min(client.right / 2);
    let scrollbar = GetSystemMetricsForDpi(SM_CXVSCROLL, dpi);
    let name_column = (client.right - size_column - scrollbar).max(0);
    SendMessageW(list, LVM_SETCOLUMNWIDTH, 0, name_column as LPARAM);
    SendMessageW(list, LVM_SETCOLUMNWIDTH, 1, size_column as LPARAM);
}

unsafe fn set_header_sort(list: HWND, sort: Sort) {
    let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
    let (column, arrow) = match sort {
        Sort::NameAsc => (0, HDF_SORTUP),
        Sort::NameDesc => (0, HDF_SORTDOWN),
        Sort::SizeAsc => (1, HDF_SORTUP),
        Sort::SizeDesc => (1, HDF_SORTDOWN),
    };
    for index in 0..=1 {
        let mut item = HDITEMW {
            mask: HDI_FORMAT,
            ..Default::default()
        };
        let data = (&mut item as *mut HDITEMW) as LPARAM;
        if SendMessageW(header, HDM_GETITEMW, index, data) != 0 {
            item.fmt &= !(HDF_SORTUP | HDF_SORTDOWN);
            if index == column {
                item.fmt |= arrow;
            }
            SendMessageW(
                header,
                HDM_SETITEMW,
                index,
                (&item as *const HDITEMW) as LPARAM,
            );
        }
    }
}

unsafe fn update_list(list: HWND, count: usize, reset: bool) {
    SendMessageW(
        list,
        LVM_SETITEMCOUNT,
        count,
        if reset { 0 } else { LVSICF_NOSCROLL as LPARAM },
    );
    if reset {
        let state = LVITEMW {
            stateMask: LVIS_SELECTED | LVIS_FOCUSED,
            ..Default::default()
        };
        SendMessageW(
            list,
            LVM_SETITEMSTATE,
            usize::MAX,
            (&state as *const LVITEMW) as LPARAM,
        );
        if count > 0 {
            SendMessageW(list, LVM_ENSUREVISIBLE, 0, 0);
        }
    }
    InvalidateRect(list, null(), 1);
}

unsafe fn notify(hwnd: HWND, lp: LPARAM) -> LRESULT {
    if lp == 0 || (*(lp as *const NMHDR)).idFrom != LIST {
        return 0;
    }
    match (*(lp as *const NMHDR)).code {
        LVN_GETDISPINFOW => {
            let item = &mut (*(lp as *mut NMLVDISPINFOW)).item;
            PANEL.with_borrow(|panel| {
                let row = panel.rows.get(item.iItem as usize);
                if item.mask & LVIF_IMAGE != 0 && item.iSubItem == 0 {
                    item.iImage = match row {
                        Some(row) if row.is_dir => panel.dir_image,
                        Some(_) => panel.file_image,
                        None => I_IMAGENONE,
                    };
                }
                if item.mask & LVIF_TEXT != 0 && !item.pszText.is_null() && item.cchTextMax > 0 {
                    let text = row
                        .map(|row| match item.iSubItem {
                            0 => row.name.as_slice(),
                            1 => row.size.as_slice(),
                            _ => &[],
                        })
                        .unwrap_or_default();
                    let len = text.len().min(item.cchTextMax as usize - 1);
                    copy_nonoverlapping(text.as_ptr(), item.pszText, len);
                    *item.pszText.add(len) = 0;
                }
            });
        }
        LVN_COLUMNCLICK => {
            let column = (*(lp as *const NMLISTVIEW)).iSubItem;
            let (list, sort, count) = PANEL.with_borrow_mut(|panel| {
                let sort = match (column, panel.sort) {
                    (0, Sort::NameAsc) => Sort::NameDesc,
                    (0, _) => Sort::NameAsc,
                    (1, Sort::SizeDesc) => Sort::SizeAsc,
                    _ => Sort::SizeDesc,
                };
                panel.sort = sort;
                panel.rows.sort_by(|a, b| sort.compare(a, b));
                (panel.list, sort, panel.rows.len())
            });
            set_header_sort(list, sort);
            update_list(list, count, true);
        }
        NM_RCLICK => {
            let mut cursor = POINT::default();
            if GetCursorPos(&mut cursor) != 0 {
                let position = (cursor.x as u16 as usize) | ((cursor.y as u16 as usize) << 16);
                PostMessageW(hwnd, WM_CONTEXTMENU, 0, position as LPARAM);
                return 1;
            }
        }
        _ => {}
    }
    0
}

unsafe fn context_menu(hwnd: HWND, coordinates: LPARAM) {
    if IsWindowVisible(hwnd) == 0 {
        return;
    }
    let polish = PANEL.with_borrow(|panel| panel.polish);
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    AppendMenuW(
        menu,
        MF_STRING,
        REFRESH as usize,
        local(polish, w!("Odśwież\tF5"), w!("Refresh\tF5")),
    );
    AppendMenuW(
        menu,
        MF_STRING,
        SETTINGS as usize,
        local(polish, w!("Ustawienia…"), w!("Settings…")),
    );
    let point = if coordinates == -1 {
        let inset = scale(10, dpi(hwnd));
        let mut point = POINT { x: inset, y: inset };
        ClientToScreen(hwnd, &mut point);
        point
    } else {
        POINT {
            x: coordinates as i16 as i32,
            y: (coordinates >> 16) as i16 as i32,
        }
    };
    let command = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
        point.x,
        point.y,
        0,
        hwnd,
        null(),
    ) as u32;
    DestroyMenu(menu);
    match command {
        REFRESH => crate::refresh_panel(),
        SETTINGS => crate::open_settings(),
        _ => {}
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            if create_list(hwnd) {
                0
            } else {
                -1
            }
        }
        WM_GETMINMAXINFO => {
            let limit = &mut *(lp as *mut MINMAXINFO);
            let dpi = dpi(hwnd);
            limit.ptMinTrackSize.x = scale(MIN_WIDTH, dpi);
            limit.ptMinTrackSize.y = scale(MIN_HEIGHT, dpi);
            0
        }
        WM_SIZE => {
            layout(hwnd);
            0
        }
        WM_DPICHANGED => {
            let rect = &*(lp as *const RECT);
            update_font(hwnd);
            SetWindowPos(
                hwnd,
                null_mut(),
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
            layout(hwnd);
            0
        }
        WM_ENTERSIZEMOVE => {
            PANEL.with_borrow_mut(|panel| {
                panel.sizing = true;
                panel.resized = false;
            });
            0
        }
        WM_SIZING => {
            PANEL.with_borrow_mut(|panel| panel.resized = true);
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_EXITSIZEMOVE => {
            let mut rect = RECT::default();
            let dpi = dpi(hwnd) as i32;
            let measured = GetWindowRect(hwnd, &mut rect) != 0;
            PANEL.with_borrow_mut(|panel| {
                panel.sizing = false;
                if panel.resized && measured {
                    panel.preferred_size = Some((
                        ((rect.right - rect.left) * 96 + dpi / 2) / dpi,
                        ((rect.bottom - rect.top) * 96 + dpi / 2) / dpi,
                    ));
                }
            });
            0
        }
        WM_CONTEXTMENU => {
            context_menu(hwnd, lp);
            0
        }
        WM_NOTIFY => notify(hwnd, lp),
        WM_SETFOCUS => {
            let list = PANEL.with_borrow(|panel| panel.list);
            if !list.is_null() {
                SetFocus(list);
            }
            0
        }
        WM_CLOSE => {
            let owner = PANEL.with_borrow(|panel| panel.owner);
            DISMISSED.store(true, Relaxed);
            crate::background::cancel();
            if !owner.is_null() && is_panel(GetForegroundWindow()) {
                SetForegroundWindow(owner);
            }
            hide();
            0
        }
        WM_NCDESTROY => {
            let font = PANEL.with_borrow_mut(|panel| {
                panel.hwnd = null_mut();
                panel.list = null_mut();
                std::mem::replace(&mut panel.font, null_mut())
            });
            if !font.is_null() {
                DeleteObject(font);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Updates and shows the panel for the active Explorer window.
///
/// # Safety
///
/// Call on the view host's UI thread. The owner must be a top-level Explorer window.
pub unsafe fn show(owner: HWND, path: &Path, rows: Vec<Row>, polish: bool, busy: bool) {
    if owner.is_null() || IsIconic(owner) != 0 || IsWindowVisible(owner) == 0 {
        hide();
        return;
    }
    let (path_changed, language_changed, mut hwnd) = PANEL.with_borrow_mut(|panel| {
        let new_owner = panel.owner != owner;
        let path_changed = new_owner || panel.path != path;
        let language_changed = panel.polish != polish;
        panel.polish = polish;
        if path_changed {
            panel.owner = owner;
            path.clone_into(&mut panel.path);
            DISMISSED.store(false, Relaxed);
        }
        if new_owner {
            panel.previous_frame = None;
        }
        (path_changed, language_changed, panel.hwnd)
    });
    if dismissed() {
        return;
    }
    if hwnd.is_null() {
        hwnd = create();
        if hwnd.is_null() {
            return;
        }
    }
    let (list, count) = PANEL.with_borrow_mut(|panel| {
        panel.rows = rows
            .into_iter()
            .map(|row| DisplayRow {
                name: row.name.encode_wide().collect(),
                size: if row.bytes.is_none() && busy {
                    vec![0x2026]
                } else {
                    size_text(row.bytes, row.partial, polish)
                },
                is_dir: row.is_dir,
                bytes: row.bytes,
            })
            .collect();
        let sort = panel.sort;
        panel.rows.sort_by(|a, b| sort.compare(a, b));
        (panel.list, panel.rows.len())
    });
    if language_changed {
        set_columns(list, polish, false);
    }
    update_list(list, count, path_changed);
    position(owner, hwnd);
}

/// Hides the panel while retaining its size and current sort order.
///
/// # Safety
///
/// Call on the view host's UI thread.
pub unsafe fn hide() {
    let hwnd = PANEL.with_borrow(|panel| panel.hwnd);
    if !hwnd.is_null() && IsWindowVisible(hwnd) != 0 {
        ShowWindow(hwnd, SW_HIDE);
    }
}

/// Recognizes the panel and native children.
///
/// # Safety
///
/// Call on the view host's UI thread.
pub unsafe fn is_panel(hwnd: HWND) -> bool {
    let panel = PANEL.with_borrow(|panel| panel.hwnd);
    !panel.is_null()
        && !hwnd.is_null()
        && (hwnd == panel || IsChild(panel, hwnd) != 0 || GetAncestor(hwnd, GA_ROOTOWNER) == panel)
}

/// Moves a visible panel when the matching Explorer frame moves.
///
/// # Safety
///
/// Call on the view host's UI thread. The owner must be a top-level Explorer window.
pub unsafe fn reposition(owner: HWND) {
    let hwnd = PANEL.with_borrow(|panel| {
        if panel.owner == owner {
            panel.hwnd
        } else {
            null_mut()
        }
    });
    if hwnd.is_null() || IsWindowVisible(hwnd) == 0 {
        return;
    }
    if IsIconic(owner) != 0 || IsWindowVisible(owner) == 0 {
        hide();
        return;
    }
    position(owner, hwnd);
}

/// Handles keyboard shortcuts addressed to the panel controls.
///
/// # Safety
///
/// Call on the view host's UI thread with the next message from its message queue.
pub unsafe fn translate_dialog(message: &MSG) -> bool {
    if message.message == WM_KEYDOWN && message.wParam == VK_F5 as usize && is_panel(message.hwnd) {
        crate::refresh_panel();
        return true;
    }
    false
}

fn compact_height(rows: usize) -> i32 {
    (63 + 19 * rows.clamp(1, 17) as i32).min(380)
}

unsafe fn position(owner: HWND, hwnd: HWND) {
    let mut frame = RECT::default();
    if DwmGetWindowAttribute(
        owner,
        DWMWA_EXTENDED_FRAME_BOUNDS as u32,
        (&mut frame as *mut RECT).cast(),
        std::mem::size_of::<RECT>() as u32,
    ) < 0
        && GetWindowRect(owner, &mut frame) == 0
    {
        return;
    }
    let visible = IsWindowVisible(hwnd) != 0;
    let frame_key = (frame.left, frame.top, frame.right, frame.bottom);
    let adjustment = PANEL.with_borrow(|panel| {
        let same_frame = visible && panel.previous_frame == Some(frame_key);
        let (width, height) = panel
            .preferred_size
            .unwrap_or_else(|| (DEFAULT_WIDTH, compact_height(panel.rows.len())));
        if panel.sizing
            || (same_frame && (panel.preferred_size.is_some() || panel.previous_height == height))
        {
            None
        } else {
            Some((width, height, same_frame))
        }
    });
    let Some((width, height, same_frame)) = adjustment else {
        return;
    };
    let monitor = MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST);
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetMonitorInfoW(monitor, &mut info) == 0 {
        return;
    }
    let work = info.rcWork;
    let dpi = dpi(owner);
    let width_px = scale(width.max(MIN_WIDTH), dpi).min(work.right - work.left);
    let height_px = scale(height.max(MIN_HEIGHT), dpi).min(work.bottom - work.top);
    if width_px <= 0 || height_px <= 0 {
        return;
    }
    let gap = scale(7, dpi);
    let fits_right = work.right - frame.right >= width_px + gap;
    let fits_left = frame.left - work.left >= width_px + gap;
    let mut current = RECT::default();
    let (x, y) = if same_frame && GetWindowRect(hwnd, &mut current) != 0 {
        (current.left, current.top)
    } else if fits_right {
        (frame.right + gap, frame.top)
    } else if fits_left {
        (frame.left - width_px - gap, frame.top)
    } else {
        (frame.right - width_px - gap, frame.top + scale(86, dpi))
    };
    let x = x.clamp(work.left, work.right - width_px);
    let y = y.clamp(work.top, work.bottom - height_px);
    PANEL.with_borrow_mut(|panel| {
        panel.previous_frame = Some(frame_key);
        panel.previous_height = height;
    });
    SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        x,
        y,
        width_px,
        height_px,
        SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn height_is_bounded_for_large_folders() {
        assert!(compact_height(4) > compact_height(1));
        assert_eq!(compact_height(10000), 380);
    }

    fn row(name: &str, bytes: Option<u64>) -> DisplayRow {
        DisplayRow {
            name: name.encode_utf16().collect(),
            size: vec![],
            is_dir: false,
            bytes,
        }
    }

    #[test]
    fn native_frame_and_list_resize_together() {
        // This is a private, hidden test window. No Explorer session is needed.
        unsafe {
            let hwnd = create();
            assert!(!hwnd.is_null());
            assert_eq!(IsWindowVisible(hwnd), 0);
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            assert_eq!(
                style & (WS_THICKFRAME | WS_CAPTION),
                WS_THICKFRAME | WS_CAPTION
            );
            let list = PANEL.with_borrow(|panel| panel.list);
            let resize = |width, height| {
                assert_ne!(
                    SetWindowPos(
                        hwnd,
                        null_mut(),
                        50,
                        50,
                        width,
                        height,
                        SWP_NOZORDER | SWP_NOACTIVATE
                    ),
                    0
                );
                let mut rect = RECT::default();
                assert_ne!(GetClientRect(list, &mut rect), 0);
                (rect.right, rect.bottom)
            };
            let first = resize(245, 180);
            let second = resize(380, 260);
            assert!(second.0 > first.0 && second.1 > first.1);
            let mut frame = RECT::default();
            assert_ne!(GetWindowRect(hwnd, &mut frame), 0);
            let xy = ((frame.top + 100) << 16) | (frame.right - 2);
            assert_eq!(
                SendMessageW(hwnd, WM_NCHITTEST, 0, xy as LPARAM),
                HTRIGHT as LRESULT
            );
            assert_ne!(
                SendMessageW(list, LVM_GETIMAGELIST, LVSIL_SMALL as usize, 0),
                0
            );
            assert_ne!(DestroyWindow(hwnd), 0);
        }
    }

    #[test]
    fn unknown_sizes_follow_measured_sizes_in_both_directions() {
        let mut rows = [
            row("unknown", None),
            row("small", Some(500)),
            row("large", Some(10_000)),
            row("empty", Some(0)),
        ];
        rows.sort_by(|a, b| Sort::SizeDesc.compare(a, b));
        assert_eq!(
            rows.iter().map(|r| r.bytes).collect::<Vec<_>>(),
            [Some(10_000), Some(500), Some(0), None]
        );
        rows.sort_by(|a, b| Sort::SizeAsc.compare(a, b));
        assert_eq!(
            rows.iter().map(|r| r.bytes).collect::<Vec<_>>(),
            [Some(0), Some(500), Some(10_000), None]
        );
    }

    #[test]
    fn windows_name_sort_compares_digits_numerically() {
        let folder2 = row("folder 2", None);
        let folder10 = row("folder 10", Some(10));
        assert_eq!(Sort::NameAsc.compare(&folder2, &folder10), Ordering::Less);
        assert_eq!(
            Sort::NameDesc.compare(&folder2, &folder10),
            Ordering::Greater
        );
    }

    #[test]
    fn display_preserves_unknown_partial_and_zero_states() {
        let format =
            |size, partial, polish| String::from_utf16(&size_text(size, partial, polish)).unwrap();
        assert_eq!(format(None, false, false), "—");
        assert_eq!(format(Some(0), false, false), "0 B");
        assert_eq!(format(Some(1536), true, true), "≈ 1,5 KiB");
        assert_eq!(format(Some(u64::MAX), false, false), "16.0 EiB");
    }
}
