//! Options: a small window painted by hand (toggles and buttons with clear hover, pressed and focus states), plus two edit
//! boxes for folder lists. Everything in it can be reached with Tab. Changes apply on OK.

use std::cell::RefCell;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DT_CENTER, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, DeleteObject,
    DrawTextW, EndPaint, ETO_OPAQUE, ExtTextOutW, HBRUSH, HDC, InvalidateRect, PAINTSTRUCT, SelectObject, SetBkColor,
    SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegDeleteTreeW, RegGetValueW, RegSetKeyValueW,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetKeyState, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN, ReleaseCapture, SetCapture, SetFocus, VK_BACK, VK_CONTROL, VK_ESCAPE, VK_LWIN, VK_MENU,
    VK_RETURN, VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const WM_MOUSELEAVE: u32 = 0x02A3;
use windows_sys::w;

use super::theme::{Metrics, Style, Theme, style_control};
use super::with_app;
use searchform::fs::volumes;
use searchform::win::{self, thousands, wide};

const CLASS: &str = "SearchForm.Options";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const APPROVED_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Id {
    StartWithWindows,
    Background,
    Updates,
    Ipc,
    Explorer,
    Removable,
    Drive(usize),
    /// One that isn't there now, but is in the index.
    Away(usize),
    Hotkey,
    Service,
    CheckNow,
    Rebuild,
    Ok,
    Cancel,
}

#[derive(Clone)]
enum Kind {
    Check(bool),
    Button,
    Hotkey,
    Heading,
    Note,
}

#[derive(Clone)]
struct Item {
    id: Option<Id>,
    kind: Kind,
    text: String,
    rect: RECT,
}

/// What the keyboard is on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Focus {
    Item(Id),
    Folders,
    Exclude,
}

/// Where Tab goes from `now`, or Shift+Tab (`back`): through all of it in the order on screen (the edit boxes come after
/// the drives and the service).
fn next_stop(items: &[Item], now: Focus, back: bool) -> Focus {
    let ids: Vec<Focus> = items.iter().filter_map(|it| it.id).map(Focus::Item).collect();
    let (above, below) = ids.split_at(ids.iter().position(|f| *f == Focus::Item(Id::Rebuild)).unwrap_or(ids.len()));
    let stops = [above, &[Focus::Folders, Focus::Exclude], below].concat();
    let at = stops.iter().position(|f| *f == now).unwrap_or(0);
    stops[(at + if back { stops.len() - 1 } else { 1 }) % stops.len()]
}

struct State {
    hwnd: HWND,
    owner: HWND,
    items: Vec<Item>,
    drives: Vec<String>,
    /// See [`Id::Away`].
    away: Vec<(String, u64)>,
    focus: Focus,
    /// The keyboard is used: what it is on is framed.
    keys: bool,
    folders: HWND,
    exclude: HWND,
    hot: Option<Id>,
    pressed: Option<Id>,
    hotkey: (u32, u32),
    recording: bool,
    theme: Theme,
    metrics: Metrics,
    edit_brush: HBRUSH,
    folders_label: RECT,
    exclude_label: RECT,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok().and_then(|mut s| s.as_mut().map(f)))
}

fn reg_string(path: &str, name: &str) -> Option<String> {
    let (p, n) = (wide(path), wide(name));
    let mut buf = vec![0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: NUL-terminated names and a buffer of the stated size.
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, p.as_ptr(), n.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size) };
    (r == 0).then(|| win::from_wide(&buf))
}

/// Start with Windows: the per-user Run entry (which the installer also sets), unless Task Manager has it disabled.
pub fn starts_with_windows() -> bool {
    let (key, name) = (wide(APPROVED_KEY), wide("SearchForm"));
    let mut approved = [0u8; 12];
    let mut size = approved.len() as u32;
    // SAFETY: NUL-terminated names and a buffer of the stated size.
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_BINARY, std::ptr::null_mut(), approved.as_mut_ptr().cast(), &mut size) };
    reg_string(RUN_KEY, "SearchForm").is_some() && !(r == 0 && approved[0] & 1 != 0)
}

pub fn set_start_with_windows(on: bool) {
    let (key, name) = (wide(RUN_KEY), wide("SearchForm"));
    // SAFETY: NUL-terminated names; a REG_SZ value with its byte length.
    unsafe {
        if on {
            let value = wide(&format!("\"{}\" --autostart", win::exe_path().display()));
            RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_SZ, value.as_ptr().cast(), (value.len() * 2) as u32);
            // A start-up entry turned off in Task Manager stays off unless this goes too.
            RegDeleteKeyValueW(HKEY_CURRENT_USER, wide(APPROVED_KEY).as_ptr(), name.as_ptr());
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr());
        }
    }
}

/// Explorer's right-click menus "Search here with SearchForm" goes into: of folders, of the space in an open one, of
/// drives. (The installer removes these keys with the app.)
const MENU_KEYS: [&str; 3] = [r"Software\Classes\Directory\shell\SearchForm", r"Software\Classes\Directory\Background\shell\SearchForm", r"Software\Classes\Drive\shell\SearchForm"];

fn in_explorer_menu() -> bool {
    reg_string(&format!(r"{}\command", MENU_KEYS[0]), "").is_some()
}

fn set_in_explorer_menu(on: bool) {
    let exe = win::exe_path().display().to_string();
    for key in MENU_KEYS {
        if !on {
            // SAFETY: a NUL-terminated key of our own.
            unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(key).as_ptr()) };
            continue;
        }
        let command = format!("\"{exe}\" --in \"%V\"");
        for (key, name, value) in [(key.to_string(), "", "Search here with SearchForm"), (key.to_string(), "Icon", &exe), (format!(r"{key}\command"), "", &command)] {
            let (k, n, v) = (wide(&key), wide(name), wide(value));
            // SAFETY: NUL-terminated names; a REG_SZ value with its byte length.
            unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, k.as_ptr(), n.as_ptr(), REG_SZ, v.as_ptr().cast(), (v.len() * 2) as u32) };
        }
    }
}

/// `Ctrl+Alt+Space`
pub fn hotkey_text(hk: (u32, u32)) -> String {
    if hk.1 == 0 {
        return "None (click to set)".into();
    }
    let mut parts = Vec::new();
    if hk.0 & MOD_CONTROL != 0 {
        parts.push("Ctrl".to_string());
    }
    if hk.0 & MOD_ALT != 0 {
        parts.push("Alt".into());
    }
    if hk.0 & MOD_SHIFT != 0 {
        parts.push("Shift".into());
    }
    if hk.0 & MOD_WIN != 0 {
        parts.push("Win".into());
    }
    let key = match hk.1 {
        0x20 => "Space".to_string(),
        0x70..=0x87 => format!("F{}", hk.1 - 0x6F),
        0x30..=0x39 | 0x41..=0x5A => ((hk.1 as u8) as char).to_string(),
        0xC0 => "`".into(),
        v => format!("Key {v:#x}"),
    };
    parts.push(key);
    parts.join("+")
}

fn key_down(vk: u16) -> bool {
    // SAFETY: plain call.
    unsafe { GetKeyState(vk as i32) < 0 }
}

fn describe_drives(skip: &[String], removable: bool) -> Vec<(String, String, bool)> {
    let vols = volumes::volumes();
    let pools = volumes::pools(&vols);
    let mut out = Vec::new();
    for v in &vols {
        let Some(letter) = v.letter() else { continue };
        let kind = match v.drive_type {
            volumes::DRIVE_FIXED => "",
            volumes::DRIVE_REMOVABLE if removable => "removable, ",
            volumes::DRIVE_REMOVABLE => continue,
            _ => continue,
        };
        let what = if v.pool {
            let members: Vec<String> = pools
                .iter()
                .find(|p| p.letter == letter)
                .map(|p| p.members.iter().map(|m| if m.label.is_empty() { "unnamed disk".into() } else { m.label.clone() }).collect())
                .unwrap_or_default();
            format!("DrivePool pool, read through its {} disks: {}", members.len(), members.join(", "))
        } else {
            format!("{kind}{}{}", v.fs, if v.label.is_empty() { String::new() } else { format!(", {}", v.label) })
        };
        let on = !skip.iter().any(|s| s.trim_end_matches('\\').eq_ignore_ascii_case(&letter));
        out.push((letter, what, on));
    }
    out.sort();
    out
}

pub fn open(owner: HWND) {
    if let Some(h) = with(|s| s.hwnd) {
        // SAFETY: our window.
        unsafe { SetForegroundWindow(h) };
        return;
    }
    let Some(settings) = with_app(|a| a.settings.clone()) else { return };
    let hinst = unsafe { GetModuleHandleW(std::ptr::null()) };
    let class = wide(CLASS);
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: hinst,
        hIcon: unsafe { LoadIconW(hinst, std::ptr::without_provenance::<u16>(1)) },
        hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
        lpszClassName: class.as_ptr(),
        ..unsafe { std::mem::zeroed() }
    };
    unsafe { RegisterClassExW(&wc) };
    let dpi = unsafe { GetDpiForWindow(owner) };
    let metrics = Metrics::create(dpi, 100);
    let theme = Theme::light();
    let (w, h) = (metrics.px(600), metrics.px(720));
    // Over the main window where it is when restored (a minimized window's rectangle is off every screen).
    let mut wp: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
    wp.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
    unsafe { GetWindowPlacement(owner, &mut wp) };
    let r = wp.rcNormalPosition;
    let (x, y) = (r.left + ((r.right - r.left) - w) / 2, r.top + 30);
    let title = wide("SearchForm Options");
    // SAFETY: an owned popup window.
    let hwnd = unsafe {
        CreateWindowExW(WS_EX_DLGMODALFRAME, class.as_ptr(), title.as_ptr(), WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN, x, y, w, h, owner, std::ptr::null_mut(), hinst, std::ptr::null())
    };
    let edit = |text: &str| {
        let t = wide(text);
        // SAFETY: a child edit control.
        let e = unsafe {
            CreateWindowExW(
                0,
                w!("EDIT"),
                t.as_ptr(),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_VSCROLL | (ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32,
                0,
                0,
                10,
                10,
                hwnd,
                std::ptr::null_mut(),
                hinst,
                std::ptr::null(),
            )
        };
        unsafe { SendMessageW(e, WM_SETFONT, metrics.font as usize, 0) };
        style_control(e, Style::Explorer);
        e
    };
    let folders = edit(&settings.index.folders.join("\r\n"));
    let exclude = edit(&settings.index.exclude.join("\r\n"));
    let drives = describe_drives(&settings.index.skip, true);
    let mut away = with_app(|a| a.engine.status().away).unwrap_or_default();
    away.retain(|a| !drives.iter().any(|d| d.0 == a.0)); // (one that is only busy)
    away.sort();
    let mut st = State {
        hwnd,
        owner,
        items: Vec::new(),
        drives: drives.iter().map(|d| d.0.clone()).collect(),
        away,
        focus: Focus::Item(Id::StartWithWindows),
        keys: false,
        folders,
        exclude,
        hot: None,
        pressed: None,
        hotkey: settings.hotkey,
        recording: false,
        edit_brush: unsafe { CreateSolidBrush(theme.panel) },
        theme,
        metrics,
        folders_label: RECT::default(),
        exclude_label: RECT::default(),
    };
    // Within its monitor's work area: placed inside it, and if it is too tall (many drives, a small screen) with
    // shorter edit boxes.
    let mut mi: windows_sys::Win32::Graphics::Gdi::MONITORINFO = unsafe { std::mem::zeroed() };
    mi.cbSize = std::mem::size_of::<windows_sys::Win32::Graphics::Gdi::MONITORINFO>() as u32;
    unsafe {
        use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MonitorFromRect};
        GetMonitorInfoW(MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST), &mut mi);
    }
    let work = mi.rcWork;
    let m = st.metrics;
    let lines = |n: i32| m.line * n + m.px(8);
    let (tallest, mut edit_h) = (work.bottom - work.top, lines(4));
    let height = build(&mut st, &settings, &drives, edit_h);
    if height > tallest {
        edit_h = (edit_h - (height - tallest + 1) / 2).max(lines(1));
        build(&mut st, &settings, &drives, edit_h);
    }
    let mut now = RECT::default();
    unsafe {
        GetWindowRect(hwnd, &mut now);
        let (ww, wh) = (now.right - now.left, now.bottom - now.top);
        let x = now.left.min(work.right - ww).max(work.left);
        let y = now.top.min(work.bottom - wh).max(work.top);
        SetWindowPos(hwnd, std::ptr::null_mut(), x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER);
    }
    STATE.with(|s| *s.borrow_mut() = Some(st));
    unsafe {
        ShowWindow(hwnd, SW_SHOW);
        EnableWindow(owner, 0);
    }
}

/// The open Options window, if there is one (boxes shown meanwhile belong on top of it).
pub fn window() -> Option<HWND> {
    with(|s| s.hwnd)
}

/// Lays the window out with edit boxes `eh` high and fits its height to the content; returns that height.
fn build(st: &mut State, s: &crate::config::Settings, drives: &[(String, String, bool)], eh: i32) -> i32 {
    let m = st.metrics;
    let pad = m.px(16);
    let row = m.line + m.px(10);
    let mut c = RECT::default();
    unsafe { GetClientRect(st.hwnd, &mut c) };
    let width = c.right - 2 * pad;
    let mut y = pad;
    let mut items: Vec<Item> = Vec::new();
    let push = |items: &mut Vec<Item>, id: Option<Id>, kind: Kind, text: String, h: i32, y: &mut i32| {
        items.push(Item { id, kind, text, rect: RECT { left: pad, top: *y, right: pad + width, bottom: *y + h } });
        *y += h;
    };
    push(&mut items, None, Kind::Heading, "General".into(), row, &mut y);
    push(&mut items, Some(Id::StartWithWindows), Kind::Check(starts_with_windows()), "Start SearchForm when I sign in to Windows".into(), row, &mut y);
    push(&mut items, Some(Id::Background), Kind::Check(s.run_in_background), "Keep running in the tray when the window is closed".into(), row, &mut y);
    push(&mut items, Some(Id::Updates), Kind::Check(s.check_updates), "Check for updates automatically".into(), row, &mut y);
    push(&mut items, Some(Id::Explorer), Kind::Check(in_explorer_menu()), "\"Search here\" in Explorer's right-click menu of folders and drives".into(), row, &mut y);
    push(&mut items, Some(Id::Ipc), Kind::Check(s.everything_ipc), "Answer Everything's IPC (es.exe, launchers; after a restart)".into(), row, &mut y);
    push(&mut items, None, Kind::Note, "Hotkey that shows the window:".into(), row, &mut y);
    y -= row;
    items.push(Item { id: Some(Id::Hotkey), kind: Kind::Hotkey, text: String::new(), rect: RECT { left: pad + m.px(230), top: y + m.px(2), right: pad + m.px(430), bottom: y + row - m.px(2) } });
    y += row + m.px(8);
    push(&mut items, None, Kind::Heading, "Drives".into(), row, &mut y);
    for (i, (letter, what, on)) in drives.iter().enumerate() {
        push(&mut items, Some(Id::Drive(i)), Kind::Check(*on), format!("{letter}   {what}"), row, &mut y);
    }
    for (i, (letter, n)) in st.away.iter().enumerate() {
        let text = format!("{letter}   not connected now; {} {} still in the index (untick to take out)", thousands(*n), if *n == 1 { "object" } else { "objects" });
        push(&mut items, Some(Id::Away(i)), Kind::Check(true), text, row, &mut y);
    }
    push(&mut items, Some(Id::Removable), Kind::Check(s.index.removable), "Index removable drives too".into(), row, &mut y);
    y += m.px(4);
    let (note, button) = if crate::service::outdated() {
        ("Fast indexing service: from an earlier version of SearchForm; please update it", "Update the service")
    } else if crate::service::running() {
        ("Fast indexing service: running (NTFS drives are read through their MFT)", "Remove the service")
    } else if crate::service::installed() {
        ("Fast indexing service: installed but not running", "Remove the service")
    } else {
        ("Fast indexing service: not installed (first indexing lists folders, which is slow)", "Install the service")
    };
    push(&mut items, None, Kind::Note, note.into(), row, &mut y);
    let bw2 = m.px(170);
    items.push(Item { id: Some(Id::Service), kind: Kind::Button, text: button.into(), rect: RECT { left: pad, top: y, right: pad + bw2, bottom: y + m.line + m.px(14) } });
    y += m.line + m.px(14) + m.px(4);
    y += m.px(8);
    st.folders_label = RECT { left: pad, top: y, right: pad + width, bottom: y + row };
    y += row;
    unsafe { MoveWindow(st.folders, pad, y, width, eh, 1) };
    y += eh + m.px(8);
    st.exclude_label = RECT { left: pad, top: y, right: pad + width, bottom: y + row };
    y += row;
    unsafe { MoveWindow(st.exclude, pad, y, width, eh, 1) };
    y += eh + m.px(12);
    let bw = m.px(130);
    let bh = m.line + m.px(14);
    items.push(Item { id: Some(Id::Rebuild), kind: Kind::Button, text: "Rebuild the index".into(), rect: RECT { left: pad, top: y, right: pad + bw, bottom: y + bh } });
    items.push(Item { id: Some(Id::CheckNow), kind: Kind::Button, text: "Check for updates".into(), rect: RECT { left: pad + bw + m.px(8), top: y, right: pad + 2 * bw + m.px(8), bottom: y + bh } });
    let right = c.right - pad;
    items.push(Item { id: Some(Id::Ok), kind: Kind::Button, text: "OK".into(), rect: RECT { left: right - m.px(188), top: y, right: right - m.px(98), bottom: y + bh } });
    items.push(Item { id: Some(Id::Cancel), kind: Kind::Button, text: "Cancel".into(), rect: RECT { left: right - m.px(90), top: y, right, bottom: y + bh } });
    y += bh + pad;
    st.items = items;
    // Fit the window's height to the content.
    let mut wr = RECT::default();
    unsafe {
        GetWindowRect(st.hwnd, &mut wr);
        let extra = (wr.bottom - wr.top) - c.bottom;
        SetWindowPos(st.hwnd, std::ptr::null_mut(), 0, 0, wr.right - wr.left, y + extra, SWP_NOMOVE | SWP_NOZORDER);
        y + extra
    }
}

fn fill(hdc: HDC, r: &RECT, color: u32) {
    // SAFETY: an opaque empty text output fills the rectangle.
    unsafe {
        SetBkColor(hdc, color);
        ExtTextOutW(hdc, 0, 0, ETO_OPAQUE, r, std::ptr::null(), 0, std::ptr::null());
    }
}

fn text(hdc: HDC, r: &RECT, s: &str, flags: u32) {
    if s.is_empty() {
        return; // DrawTextW reads the string even for a zero length
    }
    let w: Vec<u16> = s.encode_utf16().chain([0]).collect();
    let mut rr = *r;
    // SAFETY: a NUL-terminated buffer; the length excludes the NUL.
    unsafe { DrawTextW(hdc, w.as_ptr(), w.len() as i32 - 1, &mut rr, flags | DT_NOPREFIX) };
}

fn paint(st: &State, hdc: HDC) {
    let t = &st.theme;
    let m = &st.metrics;
    let mut c = RECT::default();
    unsafe {
        GetClientRect(st.hwnd, &mut c);
        SetBkMode(hdc, TRANSPARENT as i32);
    }
    fill(hdc, &c, t.back);
    unsafe {
        SelectObject(hdc, m.font);
        SetTextColor(hdc, t.fore);
    }
    text(hdc, &st.folders_label, "Folders to index as well (one per line; network shares, other file systems):", DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    text(hdc, &st.exclude_label, "Folders never to index (one per line; just a name, like node_modules, means all of that name):", DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    for it in &st.items {
        let hot = it.id.is_some() && st.hot == it.id;
        let pressed = hot && st.pressed == it.id;
        match &it.kind {
            Kind::Heading => unsafe {
                SelectObject(hdc, m.bold);
                SetTextColor(hdc, t.fore);
                text(hdc, &it.rect, &it.text, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                SelectObject(hdc, m.font);
            },
            Kind::Note => unsafe {
                SetTextColor(hdc, t.fore);
                text(hdc, &it.rect, &it.text, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_WORDBREAK);
            },
            Kind::Check(on) => {
                if hot {
                    fill(hdc, &it.rect, t.hover);
                }
                let b = m.px(14);
                let top = it.rect.top + (it.rect.bottom - it.rect.top - b) / 2;
                let bx = RECT { left: it.rect.left + m.px(4), top, right: it.rect.left + m.px(4) + b, bottom: top + b };
                fill(hdc, &bx, if *on { t.highlight } else { t.border });
                if !*on {
                    fill(hdc, &RECT { left: bx.left + 1, top: bx.top + 1, right: bx.right - 1, bottom: bx.bottom - 1 }, if pressed { t.hover } else { t.panel });
                } else {
                    unsafe { SetTextColor(hdc, t.highlight_text) };
                    text(hdc, &bx, "\u{2713}", DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                }
                unsafe { SetTextColor(hdc, t.fore) };
                let tr = RECT { left: bx.right + m.px(10), ..it.rect };
                text(hdc, &tr, &it.text, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            }
            Kind::Button => {
                let back = if pressed { t.highlight } else if hot { t.hover } else { t.panel };
                fill(hdc, &it.rect, if hot { t.highlight } else { t.border });
                fill(hdc, &RECT { left: it.rect.left + 1, top: it.rect.top + 1, right: it.rect.right - 1, bottom: it.rect.bottom - 1 }, back);
                unsafe { SetTextColor(hdc, if pressed { t.highlight_text } else { t.fore }) };
                text(hdc, &it.rect, &it.text, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
            Kind::Hotkey => {
                fill(hdc, &it.rect, if st.recording || hot { t.highlight } else { t.border });
                fill(hdc, &RECT { left: it.rect.left + 1, top: it.rect.top + 1, right: it.rect.right - 1, bottom: it.rect.bottom - 1 }, if hot && !st.recording { t.hover } else { t.panel });
                unsafe { SetTextColor(hdc, t.fore) };
                let s = if st.recording { "Press a shortcut (Esc: cancel, Backspace: none)".to_string() } else { hotkey_text(st.hotkey) };
                let tr = RECT { left: it.rect.left + m.px(8), ..it.rect };
                text(hdc, &tr, &s, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            }
        }
        if st.keys && it.id.is_some_and(|id| st.focus == Focus::Item(id)) {
            // Around it, two pixels wide: a hovered button's own frame is one.
            for d in [m.px(2), m.px(2) - 1] {
                super::frame(hdc, &RECT { left: it.rect.left - d, top: it.rect.top - d, right: it.rect.right + d, bottom: it.rect.bottom + d }, t.fore);
            }
        }
    }
}

fn hit(st: &State, x: i32, y: i32) -> Option<Id> {
    st.items.iter().find(|it| it.id.is_some() && x >= it.rect.left && x < it.rect.right && y >= it.rect.top && y < it.rect.bottom).and_then(|it| it.id)
}

fn lines(h: HWND) -> Vec<String> {
    let n = unsafe { GetWindowTextLengthW(h) };
    let mut buf = vec![0u16; n as usize + 1];
    unsafe { GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32) };
    win::from_wide(&buf).lines().map(|l| l.trim().trim_end_matches('\\').to_string()).filter(|l| !l.is_empty()).collect()
}

fn checked(st: &State, id: Id) -> bool {
    st.items.iter().any(|it| it.id == Some(id) && matches!(it.kind, Kind::Check(true)))
}

fn close(apply: bool) {
    let Some(st) = STATE.with(|s| s.borrow_mut().take()) else { return };
    if apply {
        let mut skip: Vec<String> = st.drives.iter().enumerate().filter(|(i, _)| !checked(&st, Id::Drive(*i))).map(|(_, d)| d.clone()).collect();
        // Drives left out that aren't there now (unplugged) aren't listed: they stay left out.
        let before = with_app(|a| a.settings.index.skip.clone()).unwrap_or_default();
        skip.extend(before.into_iter().filter(|b| !st.drives.iter().any(|d| d.eq_ignore_ascii_case(b.trim_end_matches('\\')))));
        let index = searchform::engine::Options {
            skip,
            folders: lines(st.folders),
            exclude: lines(st.exclude),
            removable: checked(&st, Id::Removable),
        };
        // Only when changed: an entry disabled in Task Manager stays disabled.
        if checked(&st, Id::StartWithWindows) != starts_with_windows() {
            set_start_with_windows(checked(&st, Id::StartWithWindows));
        }
        if checked(&st, Id::Explorer) != in_explorer_menu() {
            set_in_explorer_menu(checked(&st, Id::Explorer));
        }
        let forget: Vec<String> = st.away.iter().enumerate().filter(|(i, _)| !checked(&st, Id::Away(*i))).map(|(_, a)| a.0.clone()).collect();
        let (background, updates, ipc, hotkey) = (checked(&st, Id::Background), checked(&st, Id::Updates), checked(&st, Id::Ipc), st.hotkey);
        let mut taken = false;
        with_app(|a| {
            a.settings.run_in_background = background;
            a.settings.check_updates = updates;
            a.settings.everything_ipc = ipc;
            if a.settings.hotkey != hotkey {
                a.settings.hotkey = hotkey;
                taken = !a.register_hotkey();
            }
            if a.settings.index != index {
                a.settings.index = index.clone();
                a.engine.reconfigure(index);
            }
            if !forget.is_empty() {
                a.engine.forget(&forget);
            }
            a.settings.save();
        });
        if taken {
            super::message_box(st.hwnd, &format!("{} is used by another program: it won't open SearchForm.", hotkey_text(hotkey)), MB_OK | MB_ICONWARNING);
        }
    }
    unsafe {
        EnableWindow(st.owner, 1);
        DestroyWindow(st.hwnd);
        SetForegroundWindow(st.owner);
        DeleteObject(st.edit_brush);
    }
    st.metrics.destroy();
    st.theme.destroy();
}

fn click(id: Id) {
    match id {
        Id::Ok => close(true),
        Id::Cancel => close(false),
        Id::Hotkey => {
            with(|s| {
                s.recording = true;
                unsafe { InvalidateRect(s.hwnd, std::ptr::null(), 0) };
            });
        }
        Id::Rebuild => {
            let owner = with(|s| s.owner);
            with_app(|a| {
                let roots: Vec<String> = a.engine.index.read().unwrap_or_else(|p| p.into_inner()).roots.iter().map(|r| r.path.clone()).collect();
                for r in roots {
                    a.engine.rescan(&r);
                }
            });
            if let Some(o) = owner {
                unsafe { InvalidateRect(o, std::ptr::null(), 0) };
            }
        }
        Id::Service => {
            let Some(owner) = with(|s| s.owner) else { return };
            close(true);
            let install = !crate::service::installed() || crate::service::outdated();
            let h = owner as usize;
            std::thread::spawn(move || {
                let code = crate::service::run_elevated(if install { "--install-service" } else { "--uninstall-service" });
                let ok = code == Some(0);
                // SAFETY: tells the window how it went.
                unsafe { PostMessageW(h as HWND, super::WM_SERVICE, (install as usize) | ((ok as usize) << 1), 0) };
            });
        }
        Id::CheckNow => {
            if let Some(o) = with(|s| s.owner) {
                crate::update::check_now_manual(o);
            }
        }
        other => {
            with(|s| {
                for it in &mut s.items {
                    if it.id == Some(other) {
                        if let Kind::Check(on) = it.kind {
                            it.kind = Kind::Check(!on);
                        }
                    }
                }
                unsafe { InvalidateRect(s.hwnd, std::ptr::null(), 0) };
            });
        }
    }
}

/// Puts the keyboard on something.
fn set_focus(to: Focus) {
    let control = with(|s| {
        s.focus = to;
        // SAFETY: our window.
        unsafe { InvalidateRect(s.hwnd, std::ptr::null(), 0) };
        match to {
            Focus::Item(_) => s.hwnd,
            Focus::Folders => s.folders,
            Focus::Exclude => s.exclude,
        }
    });
    if let Some(h) = control {
        // SAFETY: our window or a control of it.
        unsafe { SetFocus(h) };
    }
}

/// Keys for the options window (the hotkey recorder; Tab, Space, Enter and Esc). True when handled.
pub fn dialog_message(msg: &MSG) -> bool {
    let Some((hwnd, recording, edits)) = with(|s| (s.hwnd, s.recording, [s.folders, s.exclude])) else { return false };
    if msg.hwnd != hwnd && !edits.contains(&msg.hwnd) {
        return false;
    }
    if msg.message != WM_KEYDOWN && msg.message != WM_SYSKEYDOWN {
        return false;
    }
    let vk = msg.wParam as u16;
    if recording {
        if matches!(vk, VK_SHIFT | VK_CONTROL | VK_MENU | VK_LWIN | VK_RWIN) {
            return true;
        }
        with(|s| {
            match vk {
                VK_ESCAPE => {}
                VK_BACK => s.hotkey = (0, 0),
                _ => {
                    let mut mods = 0;
                    if key_down(VK_CONTROL) {
                        mods |= MOD_CONTROL;
                    }
                    if key_down(VK_MENU) {
                        mods |= MOD_ALT;
                    }
                    if key_down(VK_SHIFT) {
                        mods |= MOD_SHIFT;
                    }
                    if key_down(VK_LWIN) || key_down(VK_RWIN) {
                        mods |= MOD_WIN;
                    }
                    // A key on its own would be taken from every program: only F13-F24, Pause and Scroll Lock go bare.
                    if mods != 0 || matches!(vk, 0x7C..=0x87 | 0x13 | 0x91) {
                        s.hotkey = (mods, vk as u32);
                    }
                }
            }
            s.recording = false;
            unsafe { InvalidateRect(s.hwnd, std::ptr::null(), 0) };
        });
        return true;
    }
    match vk {
        VK_ESCAPE => {
            close(false);
            true
        }
        VK_RETURN | VK_SPACE if msg.hwnd == hwnd => {
            // What the keyboard is on, if it shows. (Enter elsewhere is OK, and in the edit boxes a new line.)
            let on = with(|s| s.items.iter().find(|it| s.keys && it.id.is_some_and(|id| s.focus == Focus::Item(id))).cloned()).flatten();
            match on {
                Some(Item { id: Some(id), kind: Kind::Button, .. }) => click(id),
                Some(Item { id: Some(id), .. }) if vk == VK_SPACE => click(id),
                _ if vk == VK_RETURN => close(true),
                _ => {}
            }
            true
        }
        VK_TAB => {
            let to = with(|s| {
                // (The first Tab only shows where the keyboard is.)
                let there = !std::mem::replace(&mut s.keys, true) && matches!(s.focus, Focus::Item(_));
                if there { s.focus } else { next_stop(&s.items, s.focus, key_down(VK_SHIFT)) }
            });
            if let Some(to) = to {
                set_focus(to);
            }
            true
        }
        _ => false,
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let r = std::panic::catch_unwind(|| -> Option<LRESULT> {
        match msg {
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
                let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
                with(|s| paint(s, hdc));
                unsafe { EndPaint(hwnd, &ps) };
                Some(0)
            }
            WM_ERASEBKGND => Some(1),
            WM_ACTIVATE => {
                // (Back from another window: the keyboard is where it was.)
                if let Some(to) = with(|s| s.focus).filter(|_| wparam & 0xFFFF != 0) {
                    set_focus(to);
                }
                Some(0)
            }
            WM_COMMAND if (wparam >> 16) as u32 == EN_SETFOCUS => {
                with(|s| s.focus = if lparam as HWND == s.folders { Focus::Folders } else { Focus::Exclude });
                Some(0)
            }
            WM_CTLCOLOREDIT => with(|s| unsafe {
                SetTextColor(wparam as HDC, s.theme.fore);
                SetBkColor(wparam as HDC, s.theme.panel);
                s.edit_brush as LRESULT
            }),
            WM_MOUSEMOVE => {
                let (x, y) = ((lparam & 0xFFFF) as i16 as i32, ((lparam >> 16) & 0xFFFF) as i16 as i32);
                with(|s| {
                    let h = hit(s, x, y);
                    if h != s.hot {
                        s.hot = h;
                        unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
                    }
                });
                let mut tme = windows_sys::Win32::UI::Input::KeyboardAndMouse::TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<windows_sys::Win32::UI::Input::KeyboardAndMouse::TRACKMOUSEEVENT>() as u32,
                    dwFlags: windows_sys::Win32::UI::Input::KeyboardAndMouse::TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::TrackMouseEvent(&mut tme) };
                Some(0)
            }
            WM_MOUSELEAVE => {
                with(|s| {
                    s.hot = None;
                    s.pressed = None;
                    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
                });
                Some(0)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = ((lparam & 0xFFFF) as i16 as i32, ((lparam >> 16) & 0xFFFF) as i16 as i32);
                let on = with(|s| {
                    s.pressed = hit(s, x, y);
                    s.pressed.map_or(s.focus, Focus::Item)
                });
                if let Some(on) = on {
                    set_focus(on);
                }
                unsafe { SetCapture(hwnd) };
                Some(0)
            }
            WM_LBUTTONUP => {
                unsafe { ReleaseCapture() };
                let (x, y) = ((lparam & 0xFFFF) as i16 as i32, ((lparam >> 16) & 0xFFFF) as i16 as i32);
                let fire = with(|s| {
                    let p = s.pressed.take();
                    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
                    p.filter(|p| hit(s, x, y) == Some(*p))
                })
                .flatten();
                if let Some(id) = fire {
                    click(id);
                }
                Some(0)
            }
            WM_CLOSE => {
                close(false);
                Some(0)
            }
            _ => None,
        }
    });
    match r {
        Ok(Some(v)) => v,
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_goes_through_all_of_it() {
        let ids = [Some(Id::StartWithWindows), None, Some(Id::Hotkey), Some(Id::Drive(0)), Some(Id::Away(0)), Some(Id::Service), Some(Id::Rebuild), Some(Id::Ok), Some(Id::Cancel)];
        let items = ids.map(|id| Item { id, kind: Kind::Note, text: String::new(), rect: RECT::default() });
        let start = Focus::Item(Id::StartWithWindows);
        let round = |back: bool| std::iter::successors(Some(start), |f| Some(next_stop(&items, *f, back)).filter(|f| *f != start)).collect::<Vec<_>>();
        let item = |id| Focus::Item(id);
        let forth = round(false);
        assert_eq!(forth, [start, item(Id::Hotkey), item(Id::Drive(0)), item(Id::Away(0)), item(Id::Service), Focus::Folders, Focus::Exclude, item(Id::Rebuild), item(Id::Ok), item(Id::Cancel)]);
        let mut back = round(true);
        back[1..].reverse();
        assert_eq!(back, forth, "Shift+Tab: the same way back");
    }
}
