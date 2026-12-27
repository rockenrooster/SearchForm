//! The window: a search box with Match case / Whole word / Match path / Regex toggles, a filter and a menu
//! button, the results list and a status line; plus the tray icon, the global hotkey and the search thread.
//!
//! One UI thread. App state is a thread-local `RefCell`, borrowed through `with_app`; nothing that runs a modal
//! loop (menus, message boxes, drag and drop) is called inside a borrow.

pub mod list;
pub mod menu;
pub mod options;
pub mod shell;
pub mod theme;
mod tip;
pub mod tray;

use std::cell::RefCell;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE,
    DT_VCENTER, DrawTextW, ETO_OPAQUE, EndPaint, ExtTextOutW, GetMonitorInfoW, HDC, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromRect, PAINTSTRUCT, SelectObject, SetBkColor, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Ole::OleInitialize;
use windows_sys::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows_sys::Win32::UI::Controls::{
    ICC_HOTKEY_CLASS, ICC_LISTVIEW_CLASSES, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx,
    LVIS_FOCUSED, LVIS_SELECTED, LVITEMW, LVIF_STATE, LVM_ENSUREVISIBLE, LVM_GETNEXTITEM,
    LVM_SETEXTENDEDLISTVIEWSTYLE, LVM_SETIMAGELIST, LVM_SETITEMCOUNT, LVM_SETITEMSTATE,
    HDN_DIVIDERDBLCLICKA, HDN_DIVIDERDBLCLICKW, LVM_REDRAWITEMS, LVM_SETCOLUMNWIDTH, LVN_BEGINDRAG, LVN_COLUMNCLICK, LVN_ENDSCROLL, LVN_GETDISPINFOW, LVN_ITEMACTIVATE,
    LVN_ITEMCHANGED, LVN_ODFINDITEMW, LVN_ODSTATECHANGED, NM_KILLFOCUS, NM_SETFOCUS, NMHEADERW, NMITEMACTIVATE,
    LVNI_FOCUSED, LVS_EX_DOUBLEBUFFER, LVS_EX_FULLROWSELECT, LVS_EX_HEADERDRAGDROP, LVS_OWNERDATA, LVS_REPORT,
    LVS_SHAREIMAGELISTS, LVS_SHOWSELALWAYS, LVSICF_NOINVALIDATEALL, LVSICF_NOSCROLL, LVSIL_SMALL, NM_CUSTOMDRAW,
    LVM_EDITLABELW, LVM_GETEDITCONTROL, LVN_BEGINLABELEDITW, LVN_ENDLABELEDITW, LVS_EDITLABELS, LVM_GETSELECTEDCOUNT, LVM_SETSELECTIONMARK, NM_CLICK, NMHDR, NMLISTVIEW, NMLVDISPINFOW, EM_GETSEL, EM_REPLACESEL, EM_SETCUEBANNER, EM_SETSEL,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, RegisterHotKey, ReleaseCapture, SetCapture, SetFocus, UnregisterHotKey, VK_ADD, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_ESCAPE,
    VK_F1, VK_F2, VK_F3, VK_F5, VK_INSERT, VK_MENU, VK_NEXT, VK_NUMPAD0, VK_OEM_MINUS, VK_OEM_PLUS, VK_PRIOR, VK_RETURN, VK_SHIFT, VK_SUBTRACT, VK_TAB, VK_UP,
    MOD_NOREPEAT, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows_sys::Win32::UI::Shell::{NIN_SELECT, SHFILEINFOW, SHGFI_SMALLICON, SHGFI_SYSICONINDEX, SHGetFileInfoW};

const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const WM_MOUSELEAVE: u32 = 0x02A3;
use windows_sys::w;

use crate::config::{Settings, TEXT_SIZES};
use crate::priority;
use searchform::engine::{Engine, Query, Results};
use searchform::index::filetime;
use searchform::index::sort::SortKey;
use searchform::search::Mods;
use searchform::win::{self, thousands, wide};
use theme::{Metrics, Theme};

pub const WM_RESULTS: u32 = WM_APP + 2;
pub const WM_ENGINE: u32 = WM_APP + 3;
/// A boxed String to show in a message box.
const WM_TELL: u32 = WM_APP + 9;
pub const WM_SHOW: u32 = WM_APP + 4;
pub const WM_QUIT_APP: u32 = WM_APP + 5;
pub const WM_UPDATE: u32 = WM_APP + 6;
/// The fast indexing service was installed or removed (wparam: bit 0 = installed, bit 1 = it worked).
pub const WM_SERVICE: u32 = WM_APP + 7;
/// A file's own icon was loaded (wparam: entry id, lparam: epoch << 32 | icon index).
pub const WM_ICON: u32 = WM_APP + 8;
pub fn main_class() -> String {
    format!("SearchForm.Main{}", win::instance())
}
/// WM_COPYDATA from another start with `--search`: the text (UTF-16) to search for.
const SEARCH_TEXT: usize = 0x5346_5354;

const TIMER_RESEARCH: usize = 1;
const TIMER_STATUS: usize = 2;
const TIMER_TRAY: usize = 3;
const TIMER_TIP: usize = 4;
/// A column's divider was double-clicked (wparam: its index): it is made to fit what its rows in view say.
const WM_FIT: u32 = WM_APP + 10;
const HOTKEY_ID: i32 = 1;

/// The filter button's choices: label and the search they add.
pub const FILTERS: [(&str, &str); 8] = [
    ("Everything", ""),
    ("Audio", "audio:"),
    ("Compressed", "zip:"),
    ("Document", "doc:"),
    ("Executable", "exe:"),
    ("Folder", "folder:"),
    ("Picture", "pic:"),
    ("Video", "video:"),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Button {
    Case,
    Word,
    Path,
    Regex,
    Filter,
}

impl Button {
    fn hint(self) -> &'static str {
        match self {
            Button::Case => "Match case (Ctrl+I)",
            Button::Word => "Match whole words (Ctrl+B)",
            Button::Path => "Match the full path (Ctrl+U)",
            Button::Regex => "Regular expression (Ctrl+R)",
            Button::Filter => "Show only one kind of file",
        }
    }
}

/// A thread that searches: always the newest request, dropping any it didn't get to. (There are two: what someone types
/// doesn't wait for a search the window makes by itself.)
struct Searcher {
    /// The search, its number, and whether it is to run on few threads.
    slot: Mutex<Option<(u64, Query, bool)>>,
    ready: Condvar,
}

impl Searcher {
    fn submit(&self, seq: u64, q: Query, few: bool) {
        *self.slot.lock().unwrap_or_else(|p| p.into_inner()) = Some((seq, q, few));
        self.ready.notify_one();
    }
}

fn spawn_searcher(name: &str, engine: Arc<Engine>, hwnd: HWND) -> Arc<Searcher> {
    let s = Arc::new(Searcher { slot: Mutex::new(None), ready: Condvar::new() });
    let s2 = s.clone();
    let hwnd = hwnd as usize;
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || loop {
            let (seq, q, few) = {
                let mut slot = s2.slot.lock().unwrap_or_else(|p| p.into_inner());
                loop {
                    if let Some(job) = slot.take() {
                        break job;
                    }
                    slot = s2.ready.wait(slot).unwrap_or_else(|p| p.into_inner());
                }
            };
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.search_on(&q, few)))
                .unwrap_or_else(|_| Results { error: Some("The search failed (see the log).".into()), ..Default::default() });
            let boxed = Box::into_raw(Box::new((q, r)));
            // SAFETY: ownership of the box passes to the window, which frees it; if posting fails, free it here.
            if unsafe { PostMessageW(hwnd as HWND, WM_RESULTS, seq as usize, boxed as isize) } == 0 {
                drop(unsafe { Box::from_raw(boxed) });
            }
        })
        .expect("search thread");
    s
}

pub struct App {
    pub hwnd: HWND,
    edit: HWND,
    list: HWND,
    pub engine: Arc<Engine>,
    pub settings: Settings,
    pub theme: Theme,
    pub metrics: Metrics,
    results: Results,
    shown: Option<Query>,
    /// The number of the last search, and of the last one whose results came.
    seq: u64,
    came: u64,
    /// What is shown takes long to find on a few threads: refreshes use them all.
    heavy: bool,
    searcher: Arc<Searcher>,
    refresher: Arc<Searcher>,
    hot: Option<Button>,
    pressed: Option<Button>,
    buttons: Vec<(Button, RECT)>,
    edit_frame: RECT,
    status: RECT,
    tray: bool,
    /// What the tray icon says about itself.
    tray_tip: &'static str,
    taskbar_created: u32,
    /// Not closed to the tray; minimized counts as visible too.
    visible: bool,
    minimized: bool,
    /// The index has changed since the last search.
    stale: bool,
    /// A refresh after index changes is scheduled.
    refresh_armed: bool,
    /// Where the keyboard was when another window came to the front: the search box or the list.
    focus: HWND,
    /// The row under the mouse, and the cell it is over (row, column).
    hot_row: Option<usize>,
    over: Option<(usize, usize)>,
    tip: tip::Tip,
    /// The size of what is selected (None: too much of it to add up), until the selection changes.
    selected_size: std::cell::Cell<Option<Option<u64>>>,
    /// The drives of the index that aren't there now.
    away: Vec<String>,
    /// When the list was last clicked: rows stay where they are while that may be the start of a double-click.
    clicked: Option<Instant>,
    /// Enter was pressed before the results of what was typed came: the command to run once they are there.
    pending: Option<u32>,
    /// The file whose name is being edited in the list, which stays as it is until that is done.
    renaming: Option<String>,
    edit_brush: windows_sys::Win32::Graphics::Gdi::HBRUSH,
    pub update: Option<crate::update::UpdateCheckResult>,
    menus: menu::Dynamic,
    /// The list's columns by index (the order they were added; the header may show them in another).
    cols: Vec<list::Col>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Runs `f` on the app state, unless it is already borrowed further up the stack (then None).
pub fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)))
}

fn text_of(h: HWND) -> String {
    // SAFETY: the length then a buffer that large.
    unsafe {
        let n = GetWindowTextLengthW(h);
        let mut buf = vec![0u16; n as usize + 1];
        GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
        win::from_wide(&buf)
    }
}

fn key_down(vk: u16) -> bool {
    // SAFETY: plain call.
    unsafe { GetKeyState(vk as i32) < 0 }
}

/// How long the window waits before it searches again because the index changed: what that costs (its threads for as long
/// as the last search took) stays below a tenth of one processor's time in front, and a fiftieth behind other windows, but
/// for searches so slow that this would take too long.
fn refresh_delay(took: Duration, threads: usize, front: bool) -> u32 {
    let cost = (took.as_millis() as usize).saturating_mul(threads).min(1 << 20) as u32;
    if front { (cost * 10).clamp(500, 15_000) } else { (cost * 50).clamp(3000, 60_000) }
}

/// Would a search that took this long on so many threads keep the index busy for too long on four?
fn takes_long(took: Duration, threads: usize) -> bool {
    took > Duration::from_millis(if threads > 4 { 60 } else { 100 })
}

fn in_front(hwnd: HWND) -> bool {
    // SAFETY: plain call.
    unsafe { GetForegroundWindow() == hwnd }
}

/// Has a key or the mouse been touched in the last minute?
fn someone_there() -> bool {
    use windows_sys::Win32::System::SystemInformation::GetTickCount;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut last = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: a struct of the size it says.
    unsafe { GetLastInputInfo(&mut last) == 0 || GetTickCount().wrapping_sub(last.dwTime) < 60_000 }
}

/// Does nothing of a window show: is all of it behind others, or on another desktop? (With the desktop composed, Windows
/// doesn't say: no part of a window that shows again has to be painted.)
fn covered(hwnd: HWND) -> bool {
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    const POINTS: i32 = 12; // each way
    let (mut cloaked, mut r) = (0u32, RECT::default());
    // SAFETY: plain calls about our window, with out-parameters of the stated size.
    unsafe {
        if in_front(hwnd) {
            return false; // (whatever else is drawn over it)
        }
        DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED as u32, (&mut cloaked as *mut u32).cast(), 4);
        GetWindowRect(hwnd, &mut r);
        let at = |from: i32, to: i32, i: i32| from + (to - from) * (2 * i + 1) / (2 * POINTS);
        let shows = |i: i32| GetAncestor(WindowFromPoint(POINT { x: at(r.left, r.right, i % POINTS), y: at(r.top, r.bottom, i / POINTS) }), GA_ROOTOWNER) == hwnd;
        cloaked != 0 || !(0..POINTS * POINTS).any(shows)
    }
}

impl App {
    fn query(&self) -> Query {
        let s = &self.settings;
        Query {
            text: text_of(self.edit),
            filter: FILTERS[s.filter.min(FILTERS.len() - 1)].1.to_string(),
            mods: Mods { case: s.match_case, path: s.match_path, whole_word: s.whole_word, regex: s.regex, diacritics: s.match_diacritics, ..Mods::default() },
            sort: s.sort,
            desc: s.sort_desc,
            refresh: false,
        }
    }

    fn search(&mut self) {
        self.submit(false);
    }

    /// `refresh`: by itself, because the index changed.
    fn submit(&mut self, refresh: bool) {
        self.seq += 1;
        let by = if refresh { &self.refresher } else { &self.searcher };
        by.submit(self.seq, Query { refresh, ..self.query() }, refresh && !self.heavy);
        self.stale = false;
    }

    /// The index has changed: searches again after a while, unless the window is closed or minimized.
    fn changed(&mut self) {
        self.stale = true;
        if self.visible && !self.minimized && !self.refresh_armed {
            self.refresh_armed = true;
            // SAFETY: our window.
            unsafe { SetTimer(self.hwnd, TIMER_RESEARCH, refresh_delay(self.results.took, self.results.threads, in_front(self.hwnd) && someone_there()), None) };
        }
    }

    /// The time for that has come.
    fn refresh(&mut self) {
        // Not between the two clicks of a double-click: the second would open what moved there.
        // SAFETY: plain calls.
        let double = Duration::from_millis(unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime() } as u64);
        let clicked = self.clicked.and_then(|t| double.checked_sub(t.elapsed()));
        // Nor in place of a search someone waits for; nor while nobody sees the window: whether that is still so is looked
        // at again soon.
        let busy = (self.came != self.seq).then_some(Duration::from_millis(500));
        let later = clicked.or(busy).or_else(|| (self.visible && !self.minimized && covered(self.hwnd)).then_some(Duration::from_secs(2)));
        if let Some(later) = later {
            unsafe { SetTimer(self.hwnd, TIMER_RESEARCH, later.as_millis() as u32 + 1, None) };
            return;
        }
        self.refresh_armed = false;
        if self.visible && !self.minimized {
            self.submit(true);
        }
    }

    /// Minimized, SearchForm is in the background as in the tray; the window that is back searches at once.
    fn set_minimized(&mut self, minimized: bool) {
        if !self.visible || self.minimized == minimized {
            return;
        }
        self.minimized = minimized;
        if minimized {
            priority::lower();
        } else {
            priority::raise();
            self.search();
        }
    }

    /// What is shown is what the search box and the toggles say now, from the index as it is now.
    fn settled(&self) -> bool {
        self.shown.as_ref() == Some(&self.query()) && self.results.epoch == self.engine.index.read().unwrap_or_else(|p| p.into_inner()).epoch
    }

    /// Is this one of the indexed drives (or an added folder), and is it a folder?
    fn kind_of(&self, path: &str) -> (bool, bool) {
        let idx = self.engine.index.read().unwrap_or_else(|p| p.into_inner());
        idx.lookup(path).map_or((false, false), |e| (idx.parent[e as usize] == searchform::index::NONE, idx.is_dir(e)))
    }

    fn on_results(&mut self, seq: u64, q: Query, r: Results) {
        if seq != self.seq {
            return;
        }
        self.came = seq;
        if self.renaming.is_some() {
            return;
        }
        let q = Query { refresh: false, ..q }; // (the same search, whoever wanted it)
        let same = self.shown.as_ref() == Some(&q);
        self.heavy = (same && self.heavy) || takes_long(r.took, r.threads);
        // The same search again (the index changed): the selection and the focus stay on the same files, or on
        // everything if everything was selected. (Once the index was laid out anew every entry has another number, and
        // which files these were can't be told: better none than others.)
        let selected = list::send(self.list, LVM_GETSELECTEDCOUNT, 0, 0) as usize;
        let all = same && selected > 1 && selected == self.results.ids.len();
        let row = list::send(self.list, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize);
        let (mut keep, mut focused) = (Vec::new(), None);
        if same && !all && r.epoch == self.results.epoch {
            keep = self.selected_ids();
            focused = if row >= 0 { self.results.ids.get(row as usize) } else { None };
        }
        let n = r.ids.len();
        // Not sorted yet (a drive was just indexed): look again in two seconds.
        if r.ids.unsorted() && !self.refresh_armed {
            self.refresh_armed = true;
            unsafe { SetTimer(self.hwnd, TIMER_RESEARCH, 2000, None) };
        }
        self.results = r;
        let sort = q.sort;
        self.shown = Some(q);
        let flags = if same { LVSICF_NOINVALIDATEALL | LVSICF_NOSCROLL } else { 0 };
        list::send(self.list, LVM_SETITEMCOUNT, n, flags as isize);
        if all {
            set_state(self.list, usize::MAX, LVIS_SELECTED, LVIS_SELECTED);
        } else if same {
            if selected > 0 || row >= 0 {
                set_state(self.list, usize::MAX, 0, LVIS_SELECTED | LVIS_FOCUSED);
            }
            let rows = |ids: &[u32]| {
                let idx = self.engine.index.read().unwrap_or_else(|p| p.into_inner());
                if idx.epoch == self.results.epoch { self.results.ids.rows_of(&idx, sort, ids) } else { Vec::new() }
            };
            for (row, _) in rows(&keep) {
                set_state(self.list, row, LVIS_SELECTED, LVIS_SELECTED);
            }
            if let Some((row, _)) = focused.and_then(|f| rows(&[f]).pop()) {
                set_state(self.list, row, LVIS_FOCUSED, LVIS_FOCUSED);
                list::send(self.list, LVM_SETSELECTIONMARK, 0, row as isize); // where Shift+arrows select from
            }
        } else {
            set_state(self.list, usize::MAX, 0, LVIS_SELECTED | LVIS_FOCUSED);
            if n > 0 {
                list::send(self.list, LVM_ENSUREVISIBLE, 0, 0);
            }
        }
        // SAFETY: plain calls on our windows.
        unsafe { InvalidateRect(self.list, std::ptr::null(), 0) };
        if self.tip.is_shown() {
            self.show_tip(); // (another file may be under the mouse)
        }
        self.selected_size.set(None);
        self.invalidate_status();
        self.update_title();
    }

    fn update_title(&self) {
        let t = text_of(self.edit);
        let title = if t.trim().is_empty() { "SearchForm".to_string() } else { format!("{t} - SearchForm") };
        let w = wide(&title);
        // SAFETY: NUL-terminated title.
        unsafe { SetWindowTextW(self.hwnd, w.as_ptr()) };
    }

    fn invalidate_status(&self) {
        // SAFETY: our window.
        unsafe { InvalidateRect(self.hwnd, &self.status, 0) };
    }

    fn invalidate_bar(&self) {
        let mut r = RECT::default();
        // SAFETY: our window.
        unsafe {
            GetClientRect(self.hwnd, &mut r);
            r.bottom = self.edit_frame.bottom + self.metrics.px(8);
            InvalidateRect(self.hwnd, &r, 0);
        }
    }

    fn layout(&mut self) {
        let m = self.metrics;
        let mut c = RECT::default();
        // SAFETY: our window.
        unsafe { GetClientRect(self.hwnd, &mut c) };
        let pad = m.px(8);
        let bar_h = m.big_line + m.px(14);
        let top = pad;
        // Right to left: menu, filter, the four toggles.
        let mut x = c.right - pad;
        let mut buttons = Vec::new();
        let sq = bar_h;
        let place = |x: &mut i32, w: i32, b: Button, buttons: &mut Vec<(Button, RECT)>| {
            let r = RECT { left: *x - w, top, right: *x, bottom: top + bar_h };
            buttons.push((b, r));
            *x -= w + m.px(4);
        };
        place(&mut x, m.text_px(104), Button::Filter, &mut buttons);
        x -= m.px(4);
        for b in [Button::Regex, Button::Path, Button::Word, Button::Case] {
            place(&mut x, sq, b, &mut buttons);
        }
        self.buttons = buttons;
        self.edit_frame = RECT { left: pad, top, right: x, bottom: top + bar_h };
        let inset = m.px(8);
        let eh = m.big_line + m.px(2);
        // SAFETY: moving our own child windows.
        unsafe {
            MoveWindow(
                self.edit,
                self.edit_frame.left + inset,
                top + (bar_h - eh) / 2,
                (self.edit_frame.right - self.edit_frame.left - 2 * inset).max(10),
                eh,
                1,
            );
        }
        let status_h = m.line + m.px(10);
        self.status = RECT { left: 0, top: c.bottom - status_h, right: c.right, bottom: c.bottom };
        let list_top = top + bar_h + pad;
        unsafe { MoveWindow(self.list, 0, list_top, c.right, (self.status.top - list_top).max(0), 1) };
    }

    fn toggled(&self, b: Button) -> bool {
        let s = &self.settings;
        match b {
            Button::Case => s.match_case,
            Button::Word => s.whole_word,
            Button::Path => s.match_path,
            Button::Regex => s.regex,
            Button::Filter => s.filter != 0,
        }
    }

    fn paint(&self, hdc: HDC) {
        let t = &self.theme;
        let m = &self.metrics;
        let mut c = RECT::default();
        // SAFETY: GDI on the paint DC with our own fonts and brushes.
        unsafe {
            GetClientRect(self.hwnd, &mut c);
            let bar = RECT { left: 0, top: 0, right: c.right, bottom: self.edit_frame.bottom + m.px(8) };
            fill(hdc, &bar, t.back);
            // The search box: a field-coloured frame around the edit control.
            let focused = GetFocus() == self.edit;
            fill(hdc, &self.edit_frame, if focused { t.highlight } else { t.border });
            let inner = RECT { left: self.edit_frame.left + 1, top: self.edit_frame.top + 1, right: self.edit_frame.right - 1, bottom: self.edit_frame.bottom - if focused { 2 } else { 1 } };
            fill(hdc, &inner, t.panel);
            SetBkMode(hdc, TRANSPARENT as i32);
            for (b, r) in &self.buttons {
                let on = self.toggled(*b);
                let back = if self.pressed == Some(*b) && self.hot == Some(*b) {
                    t.highlight
                } else if self.hot == Some(*b) {
                    t.hover
                } else if on {
                    blend(t.back, t.highlight, 90)
                } else {
                    t.back
                };
                fill(hdc, r, back);
                if on || self.hot == Some(*b) {
                    frame(hdc, r, if on { t.highlight } else { t.border });
                }
                let (label, font): (String, _) = match b {
                    Button::Case => ("Aa".into(), m.font),
                    Button::Word => ("W".into(), m.bold),
                    Button::Path => ("\\".into(), m.bold),
                    Button::Regex => (".*".into(), m.bold),
                    Button::Filter => (format!("{}  \u{25BE}", FILTERS[self.settings.filter.min(7)].0), m.font),
                };
                SelectObject(hdc, font);
                let pressed_text = self.pressed == Some(*b) && self.hot == Some(*b);
                SetTextColor(hdc, if pressed_text { t.highlight_text } else { t.fore });
                draw(hdc, &label, r, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
            // Status line.
            fill(hdc, &self.status, t.back);
            fill(hdc, &RECT { bottom: self.status.top + 1, ..self.status }, t.border);
            SelectObject(hdc, m.font);
            let pad = m.px(10);
            let mut area = RECT { left: self.status.left + pad, top: self.status.top + 1, right: self.status.right - pad, bottom: self.status.bottom };
            let (right, color) = self.status_right();
            SetTextColor(hdc, color);
            draw(hdc, &right, &area, DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            // What is left of the line is for the other text.
            if !right.is_empty() {
                area.right -= text_width(hdc, &right) + m.px(16);
            }
            let (left, color) = self.status_left();
            SetTextColor(hdc, color);
            if area.right > area.left {
                draw(hdc, &left, &area, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            }
        }
    }

    fn status_left(&self) -> (String, u32) {
        if let Some(b) = self.hot {
            return (b.hint().to_string(), self.theme.dim);
        }
        if let Some(e) = &self.results.error {
            return (e.clone(), self.theme.error);
        }
        let n = self.results.ids.len() as u64;
        let mut s = format!("{} {}", thousands(n), if n == 1 { "object" } else { "objects" });
        if let Some(f) = &self.results.unknown {
            return (format!("{s}   ·   there is no function {f} (F1 lists them)"), self.theme.error);
        }
        if self.results.ids.unsorted() {
            s.push_str("   ·   sorting…");
        }
        if self.shown.is_some() {
            s.push_str(&format!("   ·   {:.1} ms", self.results.took.as_secs_f64() * 1000.0));
        }
        let sel = list::send(self.list, windows_sys::Win32::UI::Controls::LVM_GETSELECTEDCOUNT, 0, 0) as usize;
        if sel > 0 {
            s.push_str(&format!("   ·   {} selected", thousands(sel as u64)));
            let size = self.selected_size.get().unwrap_or_else(|| self.size_of_selection(sel));
            self.selected_size.set(Some(size));
            if let Some(bytes) = size {
                s.push_str(&format!(", {}", win::format_size(bytes)));
            }
        }
        (s, self.theme.fore)
    }

    /// The size of the `n` selected files and folders together; None if it would take long to find out which they are.
    fn size_of_selection(&self, n: usize) -> Option<u64> {
        use rayon::prelude::*;
        let ids = &self.results.ids;
        let idx = self.engine.index.read().unwrap_or_else(|p| p.into_inner());
        let size = |row: usize| ids.get(row).filter(|&id| (id as usize) < idx.len()).map_or(0, |id| idx.size(id));
        if idx.epoch != self.results.epoch {
            None
        } else if n == ids.len() {
            Some((0..n).into_par_iter().with_min_len(1 << 16).map(size).sum())
        } else {
            (n <= 100_000).then(|| list::selected_rows(self.list).into_iter().map(size).sum())
        }
    }

    fn status_right(&self) -> (String, u32) {
        let st = self.engine.status();
        if st.stopped {
            return ("Files are no longer followed after an error (see the log): please start SearchForm again".into(), self.theme.error);
        }
        (self.status_of(&st), self.theme.dim)
    }

    fn status_of(&self, st: &searchform::engine::Status) -> String {
        if !st.loaded {
            return "Loading the index…".into();
        }
        if !st.indexing.is_empty() {
            let parts: Vec<String> = st.indexing.iter().map(|(r, n)| format!("{r} {}", thousands(*n))).collect();
            return format!("Indexing {}…", parts.join(", "));
        }
        if !st.unread.is_empty() {
            return format!("{} can't be read; trying again later", st.unread.join(", "));
        }
        if let Some(u) = &self.update {
            if u.can_download {
                return format!("Update {} available (menu)", u.latest_version.map(|v| v.to_string()).unwrap_or_default());
            }
        }
        String::new()
    }

    fn painter<'a>(&'a self, idx: &'a searchform::index::Index) -> list::Paint<'a> {
        list::Paint {
            list: self.list,
            notify: self.hwnd,
            cols: &self.cols,
            ids: &self.results.ids,
            epoch: self.results.epoch,
            highlights: &self.results.highlights,
            regexes: &self.results.regexes,
            // SAFETY: plain call.
            focused: unsafe { GetFocus() } == self.list,
            hot: self.hot_row,
            away: &self.away,
            theme: &self.theme,
            metrics: &self.metrics,
            index: idx,
        }
    }

    /// The mouse is at this point of the list, or not over it (any more).
    fn hover(&mut self, at: Option<(i32, i32)>) {
        let over = at.and_then(|(x, y)| list::cell_at(self.list, x, y));
        let row = over.map(|c| c.0);
        if row != self.hot_row {
            for r in [self.hot_row, row].into_iter().flatten() {
                list::send(self.list, LVM_REDRAWITEMS, r, r as isize);
            }
            self.hot_row = row;
        }
        if over != self.over {
            self.over = over;
            self.tip.hide();
            let mut wait = 400u32;
            // SAFETY: an out-parameter of the size this asks for; our window.
            unsafe {
                SystemParametersInfoW(SPI_GETMOUSEHOVERTIME, 0, (&mut wait as *mut u32).cast(), 0);
                if over.is_some() { SetTimer(self.hwnd, TIMER_TIP, wait, None) } else { KillTimer(self.hwnd, TIMER_TIP) as usize };
            }
        }
    }

    /// The mouse has rested on a cell: if not all it says is to be seen, a tooltip shows it.
    fn show_tip(&mut self) {
        let Some((row, col)) = self.over else { return };
        let cut = {
            let idx = self.engine.index.read().unwrap_or_else(|p| p.into_inner());
            list::cut_off(&self.painter(&idx), row, col)
        };
        let Some((mut cell, text)) = cut else { return self.tip.hide() };
        // SAFETY: a rectangle is two points.
        unsafe { windows_sys::Win32::Graphics::Gdi::MapWindowPoints(self.list, std::ptr::null_mut(), (&mut cell as *mut RECT).cast(), 2) };
        self.tip.show(&text, &cell, self.metrics.font);
    }

    /// Makes a column as wide as what its rows in view say.
    fn fit_column(&mut self, column: usize) {
        let width = {
            let idx = self.engine.index.read().unwrap_or_else(|p| p.into_inner());
            list::fitting_width(&self.painter(&idx), column)
        };
        if width > 0 {
            list::send(self.list, LVM_SETCOLUMNWIDTH, column, width.min(self.metrics.px(3000)) as isize);
        }
    }

    /// The next larger or smaller text (0: Windows' own size).
    fn resize_text(&mut self, step: i32) {
        let now = self.settings.text_size;
        let size = match step {
            0 => Some(&100),
            1.. => TEXT_SIZES.iter().find(|&&s| s > now),
            _ => TEXT_SIZES.iter().rev().find(|&&s| s < now),
        };
        if let Some(&size) = size.filter(|s| **s != now) {
            // The columns as well, so that what fitted still does.
            let cols: Vec<(list::Col, i32)> = list::current(self.list, &self.cols, &self.metrics).into_iter().map(|(c, w)| (c, (w * size + now / 2) / now)).collect();
            self.settings.text_size = size;
            self.apply_metrics(self.metrics.dpi);
            self.set_columns(cols);
            self.settings.save();
            // SAFETY: our window.
            unsafe { InvalidateRect(self.hwnd, std::ptr::null(), 1) };
        }
    }

    fn set_on_top(&mut self, on: bool) {
        self.settings.on_top = on;
        // SAFETY: our window.
        unsafe { SetWindowPos(self.hwnd, if on { HWND_TOPMOST } else { HWND_NOTOPMOST }, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) };
    }

    fn selected_ids(&self) -> Vec<u32> {
        list::selected_rows(self.list).into_iter().filter_map(|row| self.results.ids.get(row)).collect()
    }

    fn paths_of(&self, ids: &[u32]) -> Vec<String> {
        let idx = self.engine.index.read().unwrap_or_else(|p| p.into_inner());
        if idx.epoch != self.results.epoch {
            return Vec::new();
        }
        ids.iter().filter(|&&id| (id as usize) < idx.len()).map(|&id| idx.path(id)).collect()
    }

    fn selected_paths(&self) -> Vec<String> {
        self.paths_of(&self.selected_ids())
    }

    /// The focused row's path, else the first selected, else the first result.
    fn current_path(&self) -> Option<String> {
        let focused = list::send(self.list, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize);
        let row = if focused >= 0 { focused as usize } else { *list::selected_rows(self.list).first().unwrap_or(&0) };
        let id = self.results.ids.get(row)?;
        self.paths_of(&[id]).pop()
    }

    fn toggle(&mut self, b: Button) {
        let s = &mut self.settings;
        match b {
            Button::Case => s.match_case = !s.match_case,
            Button::Word => s.whole_word = !s.whole_word,
            Button::Path => s.match_path = !s.match_path,
            Button::Regex => s.regex = !s.regex,
            _ => return,
        }
        self.invalidate_bar();
        self.search();
    }

    /// The sort (header arrow) without searching: at start, before the window shows.
    fn show_sort(&mut self, key: SortKey, desc: bool) {
        self.settings.sort = key;
        self.settings.sort_desc = desc;
        let col = self.cols.iter().position(|c| c.sort() == key).map_or(-1, |i| i as i32);
        list::set_sort_arrow(self.list, self.cols.len(), col, desc);
    }

    /// As a click on the column's header does: sorted so already, the other way round.
    fn sort_or_turn(&mut self, key: SortKey) {
        let desc = if self.settings.sort == key { !self.settings.sort_desc } else { key.descending_first() };
        self.set_sort(key, desc);
    }

    fn set_sort(&mut self, key: SortKey, desc: bool) {
        self.show_sort(key, desc);
        self.search();
    }

    /// Shows or hides a column (Name always stays).
    fn toggle_column(&mut self, c: list::Col) {
        if c == list::Col::Name {
            return;
        }
        let mut cols = list::current(self.list, &self.cols, &self.metrics);
        if let Some(i) = cols.iter().position(|x| x.0 == c) {
            cols.remove(i);
        } else {
            cols.push((c, c.width()));
        }
        self.set_columns(cols);
        unsafe { InvalidateRect(self.list, std::ptr::null(), 1) };
        self.settings.save();
    }

    /// Shows these columns, with their widths at 100% scaling.
    fn set_columns(&mut self, cols: Vec<(list::Col, i32)>) {
        list::set_columns(self.list, &cols, &self.metrics);
        self.cols = cols.iter().map(|x| x.0).collect();
        self.settings.columns = cols;
        let (key, desc) = (self.settings.sort, self.settings.sort_desc);
        self.show_sort(key, desc);
    }

    fn apply_metrics(&mut self, dpi: u32) {
        let cols = list::current(self.list, &self.cols, &self.metrics);
        let old = std::mem::replace(&mut self.metrics, Metrics::create(dpi, self.settings.text_size));
        self.tip.hide();
        // SAFETY: giving the controls the new fonts before the old ones go.
        unsafe {
            SendMessageW(self.edit, WM_SETFONT, self.metrics.big as usize, 1);
            SendMessageW(self.list, WM_SETFONT, self.metrics.font as usize, 1);
        }
        old.destroy();
        self.set_columns(cols);
        self.layout();
    }

    fn show(&mut self) {
        priority::raise();
        // SAFETY: our window.
        unsafe {
            ShowWindow(self.hwnd, if IsIconic(self.hwnd) != 0 { SW_RESTORE } else { SW_SHOW });
            SetForegroundWindow(self.hwnd);
            SetFocus(self.edit);
            SendMessageW(self.edit, EM_SETSEL, 0, -1);
        }
        // The WM_SIZE of a restored window came while the state was borrowed (this call): it was skipped.
        self.layout();
        (self.visible, self.minimized, self.focus) = (true, false, self.edit);
        self.search(); // (someone is here: what has changed comes in now)
    }

    fn hide(&mut self) {
        self.remember_window();
        self.hover(None);
        // SAFETY: our window.
        unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        self.visible = false;
        self.settings.save(); // it may be there until Windows shuts down
        priority::lower();
    }

    fn remember_window(&mut self) {
        let mut wp: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
        wp.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
        // SAFETY: our window.
        if unsafe { GetWindowPlacement(self.hwnd, &mut wp) } != 0 {
            let r = wp.rcNormalPosition;
            // (Counted from the corner of the work area: not the screen's, if the taskbar is at its top or left.)
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            unsafe { GetMonitorInfoW(MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST), &mut mi) };
            let (x, y) = (r.left + mi.rcWork.left - mi.rcMonitor.left, r.top + mi.rcWork.top - mi.rcMonitor.top);
            let maximized = wp.showCmd == SW_SHOWMAXIMIZED as u32 || (wp.showCmd == SW_SHOWMINIMIZED as u32 && wp.flags & WPF_RESTORETOMAXIMIZED != 0);
            self.settings.window = Some((x, y, r.right - r.left, r.bottom - r.top, maximized));
        }
        self.settings.columns = list::current(self.list, &self.cols, &self.metrics);
    }

    fn remember_search(&mut self) {
        let t = text_of(self.edit).trim().to_string();
        if t.is_empty() {
            return;
        }
        self.settings.history.retain(|h| h != &t);
        self.settings.history.insert(0, t);
        self.settings.history.truncate(50);
    }

    /// False if another program has the hotkey.
    fn register_hotkey(&self) -> bool {
        // SAFETY: our window, our id.
        unsafe {
            UnregisterHotKey(self.hwnd, HOTKEY_ID);
            let (mods, vk) = self.settings.hotkey;
            if vk != 0 && RegisterHotKey(self.hwnd, HOTKEY_ID, mods | MOD_NOREPEAT, vk) == 0 {
                win::log("the hotkey is taken by another program");
                return false;
            }
        }
        true
    }
}

fn set_state(list: HWND, row: usize, state: u32, mask: u32) {
    let item = LVITEMW { mask: LVIF_STATE, state, stateMask: mask, ..unsafe { std::mem::zeroed() } };
    list::send(list, LVM_SETITEMSTATE, row, &item as *const LVITEMW as isize);
}

/// DrawTextW for a Rust string (never with an empty buffer: DrawTextW reads the string even for a zero length).
fn draw(hdc: HDC, text: &str, r: &RECT, flags: u32) {
    if text.is_empty() {
        return;
    }
    let w: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let mut rr = *r;
    // SAFETY: a NUL-terminated buffer; the length excludes the NUL.
    unsafe { DrawTextW(hdc, w.as_ptr(), w.len() as i32 - 1, &mut rr, flags | DT_NOPREFIX) };
}

/// How wide `text` is, in the font that is selected.
fn text_width(hdc: HDC, text: &str) -> i32 {
    if text.is_empty() { 0 } else { list::extent(hdc, &text.encode_utf16().collect::<Vec<_>>()) }
}

fn fill(hdc: HDC, r: &RECT, color: u32) {
    if r.right <= r.left || r.bottom <= r.top {
        return;
    }
    // SAFETY: an opaque empty text output fills the rectangle.
    unsafe {
        SetBkColor(hdc, color);
        ExtTextOutW(hdc, 0, 0, ETO_OPAQUE, r, std::ptr::null(), 0, std::ptr::null());
    }
}

fn frame(hdc: HDC, r: &RECT, color: u32) {
    let RECT { left, top, right, bottom } = *r;
    fill(hdc, &RECT { left, top, right, bottom: top + 1 }, color);
    fill(hdc, &RECT { left, top: bottom - 1, right, bottom }, color);
    fill(hdc, &RECT { left, top, right: left + 1, bottom }, color);
    fill(hdc, &RECT { left: right - 1, top, right, bottom }, color);
}

fn blend(a: u32, b: u32, alpha: u32) -> u32 {
    let ch = |c: u32, s: u32| (c >> s) & 0xFF;
    let mix = |s: u32| (ch(a, s) * (255 - alpha) + ch(b, s) * alpha) / 255;
    mix(0) | mix(8) << 8 | mix(16) << 16
}

const ID_OPEN: u32 = 1;
const ID_REVEAL: u32 = 2;
const ID_COPY_PATH: u32 = 3;
const ID_COPY_NAME: u32 = 4;
const ID_COPY_FILES: u32 = 5;
const ID_PROPERTIES: u32 = 6;
const ID_RENAME: u32 = 7;
const ID_EXCLUDE: u32 = 8;
const ID_DISKS: u32 = 9;
const ID_CUT: u32 = 10;

fn context_menu(hwnd: HWND, at_cursor: bool) {
    let Some((paths, list)) = with_app(|a| (a.selected_paths(), a.list)) else { return };
    if paths.is_empty() {
        return;
    }
    let mut pt = POINT::default();
    // SAFETY: plain calls.
    unsafe {
        if at_cursor {
            GetCursorPos(&mut pt);
        } else {
            let focused = list::send(list, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize).max(0);
            let mut r = RECT { left: windows_sys::Win32::UI::Controls::LVIR_LABEL as i32, ..Default::default() };
            list::send(list, windows_sys::Win32::UI::Controls::LVM_GETITEMRECT, focused as usize, &mut r as *mut RECT as isize);
            pt = POINT { x: r.left + 20, y: r.bottom };
            windows_sys::Win32::Graphics::Gdi::ClientToScreen(list, &mut pt);
        }
    }
    let mut ours: Vec<(u32, &str)> = vec![
        (ID_OPEN, "&Open"),
        (ID_REVEAL, "Open &path\tCtrl+Enter"),
        (ID_COPY_PATH, "Copy full &path\tCtrl+Shift+C"),
        (ID_COPY_NAME, "Copy &name"),
        (ID_COPY_FILES, "&Copy\tCtrl+C"),
        (ID_CUT, "Cu&t\tCtrl+X"),
    ];
    if let [path] = &paths[..] {
        let (root, dir) = with_app(|a| a.kind_of(path)).unwrap_or_default();
        if !root {
            ours.push((ID_RENAME, "Rena&me\tF2"));
            if dir {
                ours.push((ID_EXCLUDE, "E&xclude this folder from the index…"));
            }
        }
        if pool_of(path).is_some() {
            ours.push((ID_DISKS, "Which pool &disk is it on?"));
        }
    }
    if let Some(id) = shell::context_menu(hwnd, &paths, pt, &ours, key_down(VK_SHIFT)) {
        command(hwnd, id, &paths);
    }
}

fn command(hwnd: HWND, id: u32, paths: &[String]) {
    if paths.is_empty() {
        return; // (copying nothing would empty the clipboard)
    }
    if matches!(id, ID_OPEN | ID_REVEAL | ID_PROPERTIES) {
        // On a drive that is only in the index: say so, instead of what Windows has to say about a missing file.
        let away = with_app(|a| a.engine.status().away).unwrap_or_default();
        let on = |p: &String| away.iter().map(|d| &d.0).find(|d| p.strip_prefix(&d[..]).is_some_and(|rest| rest.is_empty() || rest.starts_with('\\')));
        if let Some((p, drive)) = paths.iter().find_map(|p| Some((p, on(p)?))) {
            let text = format!("{p}\n\nDrive {drive} isn't connected now. SearchForm still finds its files as they were when it was last there (Tools > Options takes them out of the index).");
            message_box(hwnd, &text, MB_OK | MB_ICONINFORMATION);
            return;
        }
    }
    match id {
        ID_OPEN => {
            with_app(|a| a.remember_search());
            for p in paths.iter().take(16) {
                if !shell::open(hwnd, p) {
                    break;
                }
            }
        }
        ID_REVEAL => {
            with_app(|a| a.remember_search());
            if let Some(p) = paths.first() {
                shell::reveal(p);
            }
        }
        ID_COPY_PATH => {
            shell::copy_text(hwnd, &paths.join("\r\n"));
        }
        ID_COPY_NAME => {
            let names: Vec<&str> = paths.iter().map(|p| p.rsplit('\\').next().unwrap_or(p)).collect();
            shell::copy_text(hwnd, &names.join("\r\n"));
        }
        ID_COPY_FILES | ID_CUT => {
            shell::copy_files(hwnd, paths, id == ID_CUT);
        }
        ID_PROPERTIES => shell::properties(&paths[0]),
        ID_RENAME => rename(&paths[0]),
        ID_EXCLUDE => {
            let text = format!("Take this folder, with everything in it, out of the index?\n\n{}\n\nTools > Options > \"Folders never to index\" brings it back.", paths[0]);
            if message_box(hwnd, &text, MB_OKCANCEL | MB_ICONQUESTION) == IDOK {
                with_app(|a| {
                    a.settings.index.exclude.push(paths[0].clone());
                    a.settings.save();
                    a.engine.reconfigure(a.settings.index.clone());
                });
            }
        }
        ID_DISKS => {
            let Some(pool) = pool_of(&paths[0]) else { return };
            let (path, h) = (paths[0].clone(), hwnd as usize);
            // Apart: a sleeping disk takes seconds to answer.
            std::thread::spawn(move || {
                let disks: Vec<String> = searchform::engine::disks_of(&pool, &path).into_iter().map(|(label, real)| format!("{label}\n    {real}")).collect();
                let text = if disks.is_empty() { format!("{path}\nisn't on any of the pool's disks now.") } else { format!("{path}\nis on:\n\n{}", disks.join("\n\n")) };
                let raw = Box::into_raw(Box::new(text));
                // SAFETY: the window takes the box back; if it is gone, it is freed here.
                if unsafe { PostMessageW(h as HWND, WM_TELL, 0, raw as isize) } == 0 {
                    drop(unsafe { Box::from_raw(raw) });
                }
            });
        }
        _ => {}
    }
}

/// The pool a path is in.
fn pool_of(path: &str) -> Option<searchform::engine::Plan> {
    let pools = with_app(|a| a.engine.status().pools)?;
    pools.into_iter().find(|p| path.len() > p.path.len() && path[..p.path.len()].eq_ignore_ascii_case(&p.path))
}

/// Edits the name of the selected file in the list (the first selected one's, as in Explorer).
fn rename(path: &str) {
    let Some((list, row, root)) = with_app(|a| (a.list, list::selected_rows(a.list).first().copied(), a.kind_of(path).0)) else { return };
    let Some(row) = row.filter(|_| !root) else { return };
    with_app(|a| a.renaming = Some(path.to_string()));
    // SAFETY: our list view; it asks LVN_BEGINLABELEDIT, which wants `renaming` set.
    unsafe {
        SetFocus(list);
        if SendMessageW(list, LVM_EDITLABELW, row, 0) == 0 {
            with_app(|a| a.renaming = None);
        }
    }
}

/// What was typed in the list's edit box for the file being renamed (null: Esc).
fn renamed(hwnd: HWND, text: *const u16) {
    let Some(from) = with_app(|a| a.renaming.take()).flatten() else { return };
    if !text.is_null() {
        // SAFETY: the list view gives a NUL-terminated name.
        let name = unsafe { (0..).take_while(|&i| *text.add(i) != 0).map(|i| *text.add(i)).collect::<Vec<u16>>() };
        let name = String::from_utf16_lossy(&name);
        let name = name.trim();
        let (folder, old) = from.rsplit_once('\\').unwrap_or(("", &from));
        if name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
            message_box(hwnd, "A name can't have any of these in it:  \\ / : * ? \" < > |", MB_OK | MB_ICONWARNING);
        } else if !name.is_empty() && name != old {
            shell::rename(hwnd, &from, &format!("{folder}\\{name}"));
        }
    }
    with_app(|a| a.search()); // (it wasn't refreshed meanwhile)
}

/// Moves files to the Recycle Bin, or deletes them `for_good`. Never a whole drive or an added folder: those are
/// SearchForm's roots, not files of a search.
fn delete(hwnd: HWND, paths: &[String], for_good: bool) {
    let roots = with_app(|a| a.engine.index.read().unwrap_or_else(|p| p.into_inner()).roots.iter().map(|r| r.path.to_lowercase()).collect::<Vec<_>>()).unwrap_or_default();
    if let Some(p) = paths.iter().find(|p| roots.contains(&p.to_lowercase())) {
        message_box(hwnd, &format!("{p} is a whole indexed drive or folder: SearchForm doesn't delete those."), MB_OK | MB_ICONWARNING);
        return;
    }
    if !paths.is_empty() && shell::delete(hwnd, paths, for_good) {
        with_app(|a| a.search());
    }
}

fn popup(items: &[(u32, String, bool)]) -> isize {
    // SAFETY: a popup menu, destroyed by the caller.
    unsafe {
        let m = CreatePopupMenu();
        for (id, label, checked) in items {
            if *id == 0 {
                AppendMenuW(m, MF_SEPARATOR, 0, std::ptr::null());
            } else {
                let l = wide(label);
                AppendMenuW(m, MF_STRING | if *checked { MF_CHECKED } else { 0 }, *id as usize, l.as_ptr());
            }
        }
        m as isize
    }
}

fn track(hwnd: HWND, menu: isize, x: i32, y: i32) -> u32 {
    // SAFETY: a modal menu loop on our window; the menu is destroyed after.
    unsafe {
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(menu as HMENU, TPM_RETURNCMD | TPM_RIGHTBUTTON, x, y, hwnd, std::ptr::null());
        DestroyMenu(menu as HMENU);
        cmd as u32
    }
}

const TRAY_SHOW: u32 = 1;

/// The tray icon's menu.
fn tray_menu(hwnd: HWND, x: i32, y: i32) {
    let update = with_app(|a| a.update.clone()).flatten();
    let mut items: Vec<(u32, String, bool)> = vec![(TRAY_SHOW, "&Show SearchForm".into(), false), (0, String::new(), false)];
    items.push((menu::OPTIONS, "&Options…".into(), false));
    items.push((menu::REBUILD, "&Rebuild the Index".into(), false));
    if let Some(u) = update.filter(|u| u.can_download) {
        items.push((menu::INSTALL_UPDATE, format!("&Install Update {}", u.latest_version.map(|v| v.to_string()).unwrap_or_default()), false));
    }
    items.push((0, String::new(), false));
    items.push((menu::EXIT, "E&xit".into(), false));
    match track(hwnd, popup(&items), x, y) {
        0 => {}
        TRAY_SHOW => {
            with_app(|a| a.show());
        }
        id => run_menu(hwnd, id),
    }
}

/// Puts a search in the box (history, bookmarks) and runs it.
fn load_search(text: &str) {
    with_app(|a| {
        let w = wide(text);
        // SAFETY: NUL-terminated text.
        unsafe {
            SetWindowTextW(a.edit, w.as_ptr());
            SetFocus(a.edit);
            SendMessageW(a.edit, EM_SETSEL, 0, -1);
        }
        a.search();
    });
}

/// Writes the current results to a file: Everything File List (.efu), CSV or plain full paths (.txt).
fn export(hwnd: HWND) {
    use windows_sys::Win32::UI::Controls::Dialogs::{GetSaveFileNameW, OFN_EXPLORER, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW};
    let mut file = [0u16; 1024];
    for (d, s) in file.iter_mut().zip("Search results.efu".encode_utf16()) {
        *d = s;
    }
    let filter: Vec<u16> = "Everything File List (*.efu)\0*.efu\0CSV (*.csv)\0*.csv\0Text, one full path a line (*.txt)\0*.txt\0\0".encode_utf16().collect();
    let ext = wide("efu");
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = hwnd;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.lpstrFile = file.as_mut_ptr();
    ofn.nMaxFile = file.len() as u32;
    ofn.lpstrDefExt = ext.as_ptr();
    ofn.Flags = OFN_EXPLORER | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
    // SAFETY: a filled-in OPENFILENAMEW with buffers that outlive the modal dialog.
    if unsafe { GetSaveFileNameW(&mut ofn) } == 0 {
        return;
    }
    let path = win::from_wide(&file);
    let Some((ids, epoch, engine)) = with_app(|a| (a.results.ids.clone(), a.results.epoch, a.engine.clone())) else { return };
    let h = hwnd as usize;
    std::thread::spawn(move || {
        let text = match write_results(&path, &engine, &ids, epoch) {
            Ok(n) => format!("{} results saved to {path}.", thousands(n)),
            Err(e) => format!("The results couldn't be saved to {path}: {e}"),
        };
        tray::notify(h as HWND, "SearchForm", &text);
    });
}

/// Writes results in the form its file type says, a few thousand at a time.
fn write_results(path: &str, engine: &Engine, ids: &searchform::index::sort::Ids, epoch: u64) -> std::io::Result<u64> {
    use std::io::Write;
    let kind = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
    match kind.as_str() {
        "csv" => out.write_all("\u{feff}Name,Path,Size,Date Modified\r\n".as_bytes())?,
        "txt" => {}
        _ => out.write_all("\u{feff}Filename,Size,Date Modified,Date Created,Attributes\r\n".as_bytes())?,
    }
    let (mut row, mut written) = (0, 0);
    while row < ids.len() {
        let mut text = String::new();
        let idx = engine.index.read().unwrap_or_else(|p| p.into_inner());
        if idx.epoch != epoch {
            return Err(std::io::Error::other("the index was rebuilt meanwhile; export again"));
        }
        for id in (row..ids.len()).take(4096).filter_map(|r| ids.get(r)) {
            let i = id as usize;
            if i >= idx.len() {
                continue;
            }
            match kind.as_str() {
                "csv" => text.push_str(&format!(
                    "{},{},{},{}\r\n",
                    quote(&searchform::index::wtf8_lossy(idx.name(id))),
                    quote(&idx.parent_path(id)),
                    idx.size(id),
                    win::format_filetime(filetime(idx.mtime[i]))
                )),
                "txt" => {
                    text.push_str(&idx.path(id));
                    text.push_str("\r\n");
                }
                _ => text.push_str(&format!("{},{},{},{},{}\r\n", quote(&idx.path(id)), idx.size(id), filetime(idx.mtime[i]), filetime(idx.ctime[i]), idx.attr(id))),
            }
            written += 1;
        }
        drop(idx);
        row += 4096;
        out.write_all(text.as_bytes())?;
    }
    out.flush()?;
    Ok(written)
}

/// A menu bar (or tray menu) command.
fn run_menu(hwnd: HWND, id: u32) {
    use menu::*;
    let selected = || with_app(|a| a.selected_paths()).unwrap_or_default();
    match id {
        OPEN => command(hwnd, ID_OPEN, &selected()),
        REVEAL => command(hwnd, ID_REVEAL, &selected()),
        COPY_PATH => command(hwnd, ID_COPY_PATH, &selected()),
        COPY_NAME => command(hwnd, ID_COPY_NAME, &selected()),
        COPY_FILES => command(hwnd, ID_COPY_FILES, &selected()),
        EXPORT => export(hwnd),
        CLOSE => unsafe {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        },
        EXIT => quit(hwnd),
        SELECT_ALL => {
            with_app(|a| {
                set_state(a.list, usize::MAX, LVIS_SELECTED, LVIS_SELECTED);
                a.selected_size.set(None);
                a.invalidate_status();
            });
        }
        INVERT => {
            with_app(|a| {
                let before = list::selected_rows(a.list);
                set_state(a.list, usize::MAX, LVIS_SELECTED, LVIS_SELECTED);
                for row in before {
                    set_state(a.list, row, 0, LVIS_SELECTED);
                }
                a.selected_size.set(None);
                a.invalidate_status();
            });
        }
        RENAME => command(hwnd, ID_RENAME, &selected()),
        CUT => command(hwnd, ID_CUT, &selected()),
        DELETE | DELETE_FOR_GOOD => delete(hwnd, &selected(), id == DELETE_FOR_GOOD),
        PROPERTIES => command(hwnd, ID_PROPERTIES, &selected()),
        i if (SORT..SORT + SORTS.len() as u32).contains(&i) => {
            let key = SORTS[(i - SORT) as usize];
            with_app(|a| {
                let desc = if a.settings.sort == key { a.settings.sort_desc } else { key.descending_first() };
                a.set_sort(key, desc);
            });
        }
        ASCENDING | DESCENDING => {
            with_app(|a| {
                let key = a.settings.sort;
                a.set_sort(key, id == DESCENDING);
            });
        }
        REFRESH => {
            with_app(|a| a.search());
        }
        ON_TOP => {
            with_app(|a| {
                a.set_on_top(!a.settings.on_top);
                a.settings.save();
            });
        }
        TEXT_LARGER | TEXT_SMALLER | TEXT_NORMAL => {
            with_app(|a| a.resize_text(match id { TEXT_LARGER => 1, TEXT_SMALLER => -1, _ => 0 }));
        }
        i if (COLUMN..COLUMN + list::Col::ALL.len() as u32).contains(&i) => {
            let c = list::Col::ALL[(i - COLUMN) as usize];
            with_app(|a| a.toggle_column(c));
        }
        CASE => {
            with_app(|a| a.toggle(Button::Case));
        }
        WORD => {
            with_app(|a| a.toggle(Button::Word));
        }
        PATH => {
            with_app(|a| a.toggle(Button::Path));
        }
        REGEX => {
            with_app(|a| a.toggle(Button::Regex));
        }
        DIACRITICS => {
            with_app(|a| {
                a.settings.match_diacritics = !a.settings.match_diacritics;
                a.search();
            });
        }
        i if (FILTER..FILTER + FILTERS.len() as u32).contains(&i) => {
            with_app(|a| {
                a.settings.filter = (i - FILTER) as usize;
                a.invalidate_bar();
                a.search();
            });
        }
        CLEAR_HISTORY => {
            with_app(|a| {
                a.settings.history.clear();
                a.settings.save();
            });
        }
        i if (HISTORY..HISTORY + 50).contains(&i) => {
            if let Some(h) = with_app(|a| a.settings.history.get((i - HISTORY) as usize).cloned()).flatten() {
                load_search(&h);
            }
        }
        ADD_BOOKMARK => {
            with_app(|a| {
                let t = text_of(a.edit).trim().to_string();
                if !t.is_empty() && !a.settings.bookmarks.iter().any(|b| b.1 == t) {
                    a.settings.bookmarks.push((t.clone(), t));
                    a.settings.save();
                }
            });
        }
        i if (BOOKMARK..BOOKMARK + 100).contains(&i) => {
            if let Some(b) = with_app(|a| a.settings.bookmarks.get((i - BOOKMARK) as usize).map(|b| b.1.clone())).flatten() {
                load_search(&b);
            }
        }
        i if (REMOVE_BOOKMARK..REMOVE_BOOKMARK + 100).contains(&i) => {
            with_app(|a| {
                let n = (i - REMOVE_BOOKMARK) as usize;
                if n < a.settings.bookmarks.len() {
                    a.settings.bookmarks.remove(n);
                    a.settings.save();
                }
            });
        }
        OPTIONS => options::open(hwnd),
        REBUILD => {
            with_app(|a| {
                let roots: Vec<String> = a.engine.index.read().unwrap_or_else(|p| p.into_inner()).roots.iter().map(|r| r.path.clone()).collect();
                for r in roots {
                    a.engine.rescan(&r);
                }
            });
        }
        HELP => help(hwnd),
        UPDATES => crate::update::check_now_manual(hwnd),
        ABOUT => about(hwnd),
        INSTALL_UPDATE => crate::update::install_from_ui(hwnd),
        _ => {}
    }
}

pub fn message_box(hwnd: HWND, text: &str, flags: MESSAGEBOX_STYLE) -> i32 {
    let (t, c) = (wide(text), wide("SearchForm"));
    // SAFETY: NUL-terminated strings; a modal box (never called inside an app borrow).
    unsafe { MessageBoxW(hwnd, t.as_ptr(), c.as_ptr(), flags) }
}

fn help(hwnd: HWND) {
    message_box(
        hwnd,
        "Type to search file and folder names on every indexed drive.\n\n\
         a b\tboth a and b\n\
         a|b\ta or b\n\
         !a\tnot a\n\
         <a|b> c\tgroups\n\
         \"a b\"\ta phrase with a space\n\
         *.mp3  a?c\twildcards (match the whole name)\n\
         c:\\users\\ x\tmatch in the full path (any \\ does)\n\
         c:\\work\\*.txt\tright in that folder (**.txt: anywhere below it)\n\n\
         case:  path:  ww:  wfn:  diacritics:  regex:  file:  folder:\n\
         ext:jpg;png   size:>100mb   size:1mb..2mb   size:huge   (folders: total size)\n\
         dm:today   dm:last3days   dm:prevmonth   dm:2024   dm:>2024-05-01   dc:thisyear\n\
         parent:c:\\windows   (right in it)   ancestor:c:\\windows   (anywhere below)\n\
         parentname:src   ancestorname:temp   location:\\users\\\n\
         name:  stem:  prefix:  suffix:  startwith:abc  endwith:.log   len:>50   depth:2\n\
         attrib:H   empty:   root:   child:*.mkv   childcount:>100   (what is right in a folder)\n\
         dupe:   dupe:name;size   sizedupe:   unique:   (among the results)\n\
         audio:  video:  pic:  doc:  zip:  exe:\n\n\
         Enter opens, Ctrl+Enter opens the folder, Alt+Enter shows Properties,\n\
         Ctrl+Shift+C copies the path, Delete sends to the Recycle Bin.\n\
         Tab goes to the list and back, Ctrl+H to recent searches, Ctrl+1 to 8 sort.",
        MB_OK | MB_ICONINFORMATION,
    );
}

fn about(hwnd: HWND) {
    let status = with_app(|a| a.engine.status()).unwrap_or_default();
    let methods: Vec<String> = status
        .methods
        .iter()
        .map(|(r, m)| format!("{r} {}", if *m == searchform::engine::Method::Mft { "(MFT)" } else { "(folder listing)" }))
        .collect();
    let live = with_app(|a| a.engine.index.read().map(|i| i.live).unwrap_or(0)).unwrap_or(0);
    message_box(
        hwnd,
        &format!(
            "SearchForm {}\n\nInstant file search for Windows, written in Rust.\nStableBit DrivePool pools are indexed through their member disks.\n\n{} files and folders indexed.\n{}\n\nhttps://github.com/rockenrooster/SearchForm",
            crate::VERSION,
            thousands(live as u64),
            methods.join("\n")
        ),
        MB_OK | MB_ICONINFORMATION,
    );
}

pub fn quit(hwnd: HWND) {
    // SAFETY: our window.
    unsafe { DestroyWindow(hwnd) };
}

/// What a key does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Do {
    /// A command of the menu.
    Menu(u32),
    /// Sort by this; if it is sorted so already, the other way round.
    Sort(SortKey),
    /// To the search box, with its text selected.
    SearchBox,
    /// From the search box to the list and back.
    Switch,
    /// From the search box into the list, to the first result or on from where it was.
    IntoList,
    /// From the list back to the search box.
    Back,
    /// The recent searches, below the search box.
    Recent,
    /// Enter in the search box: this, with the first result.
    First(u32),
    /// Esc in the search box: empties it, or closes the window.
    Escape,
    SelectText,
    DeleteWord,
}

/// Where a key is pressed.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    SearchBox,
    List,
    /// In the window, but in neither.
    Window,
}

/// What a key does in the window, with these held down: Everything's shortcuts. (None: it is left to the control.)
fn shortcut(vk: u16, (ctrl, shift, alt): (bool, bool, bool), at: Place) -> Option<Do> {
    use menu::*;
    // (Ctrl and Alt together are AltGr, which types characters.)
    let anywhere = match (ctrl, alt) {
        (true, false) => match vk {
            0x31 => Do::Sort(SortKey::Name), // 1
            0x32 => Do::Sort(SortKey::Path),
            0x33 => Do::Sort(SortKey::Size),
            0x34 => Do::Sort(SortKey::Ext),
            0x36 => Do::Sort(SortKey::Mtime), // (5 is the type, which SearchForm doesn't sort by)
            0x37 => Do::Sort(SortKey::Ctime),
            0x38 => Do::Sort(SortKey::Attr),
            0x30 | VK_NUMPAD0 => Do::Menu(TEXT_NORMAL), // 0
            VK_ADD | VK_OEM_PLUS => Do::Menu(TEXT_LARGER),
            VK_SUBTRACT | VK_OEM_MINUS => Do::Menu(TEXT_SMALLER),
            0x42 => Do::Menu(WORD),         // B
            0x44 => Do::Menu(ADD_BOOKMARK), // D
            0x46 => Do::SearchBox,          // F
            0x48 => Do::Recent,             // H
            0x49 => Do::Menu(CASE),         // I
            0x4D => Do::Menu(DIACRITICS),   // M
            0x50 => Do::Menu(OPTIONS),      // P
            0x51 => Do::Menu(EXIT),         // Q
            0x52 => Do::Menu(REGEX),        // R
            0x53 => Do::Menu(EXPORT),       // S
            0x54 => Do::Menu(ON_TOP),       // T
            0x55 => Do::Menu(PATH),         // U
            0x57 => Do::Menu(CLOSE),        // W
            VK_F1 => Do::Menu(ABOUT),
            VK_F3 => Do::SearchBox,
            VK_F5 => Do::Menu(REFRESH),
            _ => return in_place(vk, (ctrl, shift, alt), at),
        },
        (false, true) => match vk {
            0x44 => Do::SearchBox, // D
            VK_UP | VK_DOWN => Do::Recent,
            _ => return in_place(vk, (ctrl, shift, alt), at),
        },
        (false, false) => match vk {
            VK_F1 => Do::Menu(HELP),
            VK_F3 => Do::SearchBox,
            VK_F5 => Do::Menu(REFRESH),
            VK_TAB => Do::Switch,
            _ => return in_place(vk, (ctrl, shift, alt), at),
        },
        _ => return None,
    };
    Some(anywhere)
}

/// What the other keys do in the search box or the list.
fn in_place(vk: u16, (ctrl, shift, alt): (bool, bool, bool), at: Place) -> Option<Do> {
    use menu::*;
    let open = |ours: [u32; 3]| ours[if alt { 2 } else { ctrl as usize }];
    Some(match (at, vk) {
        (Place::SearchBox, VK_RETURN) => Do::First(open([ID_OPEN, ID_REVEAL, ID_PROPERTIES])),
        (Place::SearchBox, VK_DOWN | VK_UP | VK_NEXT | VK_PRIOR) => Do::IntoList,
        (Place::SearchBox, VK_ESCAPE) => Do::Escape,
        (Place::SearchBox, VK_BACK) if ctrl => Do::DeleteWord,
        (Place::SearchBox, 0x41) if ctrl => Do::SelectText, // A
        (Place::List, VK_RETURN) => Do::Menu(open([OPEN, REVEAL, PROPERTIES])),
        (Place::List, VK_ESCAPE) => Do::Back,
        (Place::List, VK_F2) => Do::Menu(RENAME),
        (Place::List, VK_DELETE) => Do::Menu(if shift { DELETE_FOR_GOOD } else { DELETE }),
        (Place::List, 0x41) if ctrl => Do::Menu(SELECT_ALL),                                     // A
        (Place::List, 0x43) if ctrl => Do::Menu(if shift { COPY_PATH } else { COPY_FILES }), // C
        (Place::List, 0x58) if ctrl => Do::Menu(CUT),                                            // X
        (Place::List, VK_INSERT) if ctrl => Do::Menu(COPY_FILES),
        _ => return None,
    })
}

/// Handles keys (and the mouse over the list) before the controls see them. True when handled.
fn pre_translate(msg: &MSG) -> bool {
    let Some((hwnd, edit, list)) = with_app(|a| (a.hwnd, a.edit, a.list)) else { return false };
    let at = match msg.hwnd {
        h if h == edit => Place::SearchBox,
        h if h == list => Place::List,
        h if h == hwnd => Place::Window,
        _ => return false,
    };
    match msg.message {
        WM_KEYDOWN | WM_SYSKEYDOWN => {}
        WM_CHAR => {
            // Typing in the list goes to the search box.
            if at == Place::List && msg.wParam >= 32 && !key_down(VK_CONTROL) {
                // SAFETY: plain calls on our windows.
                unsafe {
                    SetFocus(edit);
                    SendMessageW(edit, WM_CHAR, msg.wParam, msg.lParam);
                }
                return true;
            }
            return false;
        }
        WM_MOUSEMOVE if at == Place::List => {
            let (x, y) = ((msg.lParam & 0xFFFF) as i16 as i32, ((msg.lParam >> 16) & 0xFFFF) as i16 as i32);
            with_app(|a| a.hover(Some((x, y))));
            return false;
        }
        WM_MOUSELEAVE if at == Place::List => {
            with_app(|a| a.hover(None));
            return false;
        }
        // (Ctrl and the wheel; the low word are the keys held down.)
        WM_MOUSEWHEEL if msg.wParam & 0x8 != 0 => {
            let up = (msg.wParam >> 16) as u16 as i16 > 0;
            with_app(|a| a.resize_text(if up { 1 } else { -1 }));
            return true;
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            with_app(|a| a.tip.hide());
            return false;
        }
        _ => return false,
    }
    with_app(|a| a.tip.hide());
    let held = (key_down(VK_CONTROL), key_down(VK_SHIFT), key_down(VK_MENU));
    let Some(what) = shortcut(msg.wParam as u16, held, at) else { return false };
    if msg.message == WM_SYSKEYDOWN {
        // Windows has to see that Alt was held for another key: alone, letting go of it goes to the menu bar.
        // SAFETY: as the control would have passed it on.
        unsafe { DefWindowProcW(hwnd, msg.message, msg.wParam, msg.lParam) };
    }
    match what {
        Do::Menu(id) => run_menu(hwnd, id),
        Do::Sort(key) => {
            with_app(|a| a.sort_or_turn(key));
        }
        Do::Recent => recent(hwnd),
        Do::SearchBox => select_text(edit),
        // SAFETY: a control of our window.
        Do::Back => _ = unsafe { SetFocus(edit) },
        Do::Switch if at == Place::List => select_text(edit),
        Do::Switch | Do::IntoList => {
            // SAFETY: plain calls on our windows.
            unsafe { SetFocus(list) };
            if list::send(list, LVM_GETSELECTEDCOUNT, 0, 0) == 0 {
                // (The row that had the keyboard before, else the first.)
                let row = list::send(list, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize).max(0) as usize;
                set_state(list, row, LVIS_SELECTED | LVIS_FOCUSED, LVIS_SELECTED | LVIS_FOCUSED);
            } else if what == Do::IntoList {
                list::send(list, WM_KEYDOWN, msg.wParam, msg.lParam);
            }
        }
        Do::First(id) => {
            // Not on an earlier search's results: if those are still shown, on this one's once they come.
            let path = with_app(|a| {
                if a.settled() {
                    return a.current_path();
                }
                a.pending = Some(id);
                None
            })
            .flatten();
            if let Some(p) = path {
                command(hwnd, id, &[p]);
            }
        }
        Do::Escape if text_of(edit).is_empty() => {
            with_app(|a| a.hide());
        }
        // SAFETY: NUL-terminated text.
        Do::Escape => _ = unsafe { SetWindowTextW(edit, w!("")) },
        Do::SelectText => _ = list::send(edit, EM_SETSEL, 0, -1),
        Do::DeleteWord => {
            let t: Vec<char> = text_of(edit).chars().collect();
            let (mut start, mut end) = (0u32, 0u32);
            // SAFETY: out-parameters.
            unsafe { SendMessageW(edit, EM_GETSEL, &mut start as *mut u32 as usize, &mut end as *mut u32 as isize) };
            let mut i = (end as usize).min(t.len());
            while i > 0 && t[i - 1] == ' ' {
                i -= 1;
            }
            while i > 0 && t[i - 1] != ' ' {
                i -= 1;
            }
            // SAFETY: NUL-terminated text.
            unsafe {
                SendMessageW(edit, EM_SETSEL, i, end as isize);
                SendMessageW(edit, EM_REPLACESEL, 1, w!("") as isize);
            }
        }
    }
    true
}

/// The keyboard goes to the search box, whose text is selected.
fn select_text(edit: HWND) {
    // SAFETY: plain calls on our control.
    unsafe {
        SetFocus(edit);
        SendMessageW(edit, EM_SETSEL, 0, -1);
    }
}

/// The recent searches to choose from, below the search box.
fn recent(hwnd: HWND) {
    let Some((mut at, items)) = with_app(|a| {
        let items = a.settings.history.iter().take(20).enumerate().map(|(i, h)| (menu::HISTORY + i as u32, menu::shorten(h), false)).collect::<Vec<_>>();
        (POINT { x: a.edit_frame.left, y: a.edit_frame.bottom }, items)
    }) else {
        return;
    };
    if !items.is_empty() {
        // SAFETY: our window, a point of our own.
        unsafe { windows_sys::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut at) };
        let id = track(hwnd, popup(&items), at.x, at.y);
        if id != 0 {
            run_menu(hwnd, id);
        }
    }
}

fn button_at(x: i32, y: i32) -> Option<Button> {
    with_app(|a| a.buttons.iter().find(|(_, r)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(b, _)| *b)).flatten()
}

fn click(hwnd: HWND, b: Button) {
    match b {
        Button::Filter => {
            let Some((r, current)) = with_app(|a| (a.buttons.iter().find(|x| x.0 == Button::Filter).map(|x| x.1), a.settings.filter)) else { return };
            let Some(r) = r else { return };
            let items: Vec<(u32, String, bool)> = FILTERS.iter().enumerate().map(|(i, f)| (200 + i as u32, f.0.to_string(), i == current)).collect();
            let mut pt = POINT { x: r.left, y: r.bottom };
            unsafe { windows_sys::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut pt) };
            let cmd = track(hwnd, popup(&items), pt.x, pt.y);
            if cmd >= 200 {
                with_app(|a| {
                    a.settings.filter = (cmd - 200) as usize;
                    a.invalidate_bar();
                    a.search();
                });
            }
        }
        b => {
            with_app(|a| a.toggle(b));
        }
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match std::panic::catch_unwind(|| handle(hwnd, msg, wparam, lparam)) {
        Ok(Some(r)) => r,
        Ok(None) => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        Err(_) => {
            win::log(&format!("panic in window message {msg:#x}"));
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

fn handle(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    if let Some(r) = shell::menu_message(msg, wparam, lparam).filter(|_| matches!(msg, WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR)) {
        return Some(r);
    }
    match msg {
        WM_INITMENUPOPUP => {
            with_app(|a| menu::prepare(wparam as HMENU, &a.menus, &a.settings, a.update.as_ref(), &a.cols));
            Some(0)
        }
        WM_SIZE => {
            let minimized = wparam as u32 == SIZE_MINIMIZED;
            with_app(|a| {
                if !minimized {
                    a.layout();
                }
                a.set_minimized(minimized);
            });
            Some(0)
        }
        WM_GETMINMAXINFO => {
            // SAFETY: lparam is a MINMAXINFO for this message.
            let mm = unsafe { &mut *(lparam as *mut MINMAXINFO) };
            let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;
            mm.ptMinTrackSize = POINT { x: 420 * dpi / 96, y: 240 * dpi / 96 };
            Some(0)
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
            // SAFETY: the paint cycle of our window.
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            with_app(|a| a.paint(hdc));
            unsafe { EndPaint(hwnd, &ps) };
            Some(0)
        }
        WM_ERASEBKGND => Some(1),
        WM_CTLCOLOREDIT => {
            let hdc = wparam as HDC;
            with_app(|a| {
                // SAFETY: the edit's DC for this message.
                unsafe {
                    SetTextColor(hdc, a.theme.fore);
                    SetBkColor(hdc, a.theme.panel);
                }
                a.edit_brush as LRESULT
            })
        }
        WM_COMMAND => {
            let code = (wparam >> 16) as u32;
            if lparam == 0 && code == 0 {
                run_menu(hwnd, (wparam & 0xFFFF) as u32);
                return Some(0);
            }
            if code == EN_CHANGE {
                with_app(|a| {
                    a.pending = None;
                    a.search();
                    a.update_title();
                });
            } else if code == EN_SETFOCUS || code == EN_KILLFOCUS {
                with_app(|a| a.invalidate_bar());
            }
            Some(0)
        }
        WM_NOTIFY => on_notify(hwnd, lparam),
        WM_MOUSEMOVE => {
            let (x, y) = ((lparam & 0xFFFF) as i16 as i32, ((lparam >> 16) & 0xFFFF) as i16 as i32);
            let b = button_at(x, y);
            with_app(|a| {
                if a.hot != b {
                    a.hot = b;
                    a.invalidate_bar();
                    a.invalidate_status();
                }
            });
            let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
            unsafe { TrackMouseEvent(&mut tme) };
            Some(0)
        }
        WM_MOUSELEAVE => {
            with_app(|a| {
                a.hot = None;
                a.pressed = None;
                a.invalidate_bar();
                a.invalidate_status();
            });
            Some(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = ((lparam & 0xFFFF) as i16 as i32, ((lparam >> 16) & 0xFFFF) as i16 as i32);
            let b = button_at(x, y);
            with_app(|a| {
                a.pressed = b;
                a.invalidate_bar();
                if b.is_none() && x >= a.edit_frame.left && x < a.edit_frame.right && y >= a.edit_frame.top && y < a.edit_frame.bottom {
                    unsafe { SetFocus(a.edit) };
                }
            });
            if b.is_some() {
                unsafe { SetCapture(hwnd) };
            }
            Some(0)
        }
        WM_LBUTTONUP => {
            unsafe { ReleaseCapture() };
            let (x, y) = ((lparam & 0xFFFF) as i16 as i32, ((lparam >> 16) & 0xFFFF) as i16 as i32);
            let b = button_at(x, y);
            let pressed = with_app(|a| {
                let p = a.pressed.take();
                a.invalidate_bar();
                p
            })
            .flatten();
            if let (Some(p), Some(b)) = (pressed, b) {
                if p == b {
                    click(hwnd, b);
                }
            }
            Some(0)
        }
        WM_CONTEXTMENU => {
            let (from_list, header) = with_app(|a| (a.list == wparam as HWND, list::send(a.list, windows_sys::Win32::UI::Controls::LVM_GETHEADER, 0, 0) as HWND == wparam as HWND)).unwrap_or((false, false));
            if header {
                let shown = with_app(|a| a.cols.clone()).unwrap_or_default();
                let items: Vec<(u32, String, bool)> = list::Col::ALL[1..].iter().enumerate().map(|(i, c)| (menu::COLUMN + 1 + i as u32, c.title().to_string(), shown.contains(c))).collect();
                let (x, y) = ((lparam & 0xFFFF) as i16 as i32, ((lparam >> 16) & 0xFFFF) as i16 as i32);
                let cmd = track(hwnd, popup(&items), x, y);
                if cmd != 0 {
                    run_menu(hwnd, cmd);
                }
                return Some(0);
            }
            if from_list {
                context_menu(hwnd, lparam != -1);
                return Some(0);
            }
            None
        }
        WM_TIMER => {
            match wparam {
                TIMER_RESEARCH => {
                    unsafe { KillTimer(hwnd, TIMER_RESEARCH) };
                    with_app(|a| a.refresh());
                }
                TIMER_STATUS => {
                    let busy = with_app(|a| {
                        a.invalidate_status();
                        let s = a.engine.status();
                        let tip = if s.stopped {
                            "SearchForm (stopped after an error: please start it again)"
                        } else if !s.indexing.is_empty() {
                            "SearchForm (indexing…)"
                        } else {
                            "SearchForm"
                        };
                        // (Explorer is only asked if that changes something.)
                        if a.tray && std::mem::replace(&mut a.tray_tip, tip) != tip {
                            tray::set_tip(a.hwnd, tip);
                        }
                        let away: Vec<String> = s.away.into_iter().map(|d| d.0).collect();
                        if a.away != away {
                            a.away = away;
                            unsafe { InvalidateRect(a.list, std::ptr::null(), 0) };
                        }
                        !s.loaded || !s.indexing.is_empty()
                    })
                    .unwrap_or(false);
                    if !busy {
                        unsafe { KillTimer(hwnd, TIMER_STATUS) };
                    }
                }
                TIMER_TRAY => {
                    let done = with_app(|a| {
                        a.tray = tray::add(a.hwnd, a.tray_tip);
                        a.tray
                    })
                    .unwrap_or(true);
                    if done {
                        unsafe { KillTimer(hwnd, TIMER_TRAY) };
                    }
                }
                TIMER_TIP => {
                    unsafe { KillTimer(hwnd, TIMER_TIP) };
                    with_app(|a| a.show_tip());
                }
                crate::update::TIMER_UPDATE => crate::update::on_timer(hwnd),
                _ => {}
            }
            Some(0)
        }
        WM_RESULTS => {
            // SAFETY: posted by the search thread with a boxed (Query, Results) it handed over.
            let boxed = unsafe { Box::from_raw(lparam as *mut (Query, Results)) };
            let (q, r) = *boxed;
            // (Results dropped here if the window is in the middle of something.)
            let ready = with_app(|a| {
                a.on_results(wparam as u64, q, r);
                if a.settled() { a.pending.take().zip(a.current_path()) } else { None }
            })
            .flatten();
            if let Some((id, p)) = ready {
                command(hwnd, id, &[p]);
            }
            Some(0)
        }
        WM_FIT => {
            with_app(|a| a.fit_column(wparam));
            Some(0)
        }
        WM_TELL => {
            // SAFETY: posted with a boxed String handed over.
            let text = unsafe { Box::from_raw(lparam as *mut String) };
            message_box(hwnd, &text, MB_OK | MB_ICONINFORMATION);
            Some(0)
        }
        WM_COPYDATA => {
            // SAFETY: WM_COPYDATA's lparam is a COPYDATASTRUCT valid for this call.
            let cds = unsafe { &*(lparam as *const windows_sys::Win32::System::DataExchange::COPYDATASTRUCT) };
            if cds.dwData != SEARCH_TEXT || cds.lpData.is_null() {
                return None;
            }
            // SAFETY: that many bytes of UTF-16 at lpData (sent by `send_search`).
            let w = unsafe { std::slice::from_raw_parts(cds.lpData as *const u16, cds.cbData as usize / 2) };
            load_search(&win::from_wide(w));
            with_app(|a| a.show());
            Some(1)
        }
        WM_ENGINE => {
            with_app(|a| {
                a.changed();
                unsafe { SetTimer(hwnd, TIMER_STATUS, 1000, None) };
                a.invalidate_status();
            });
            Some(0)
        }
        WM_HOTKEY => {
            with_app(|a| {
                let fg = unsafe { GetForegroundWindow() } == a.hwnd;
                if a.visible && fg { a.hide() } else { a.show() }
            });
            Some(0)
        }
        tray::WM_TRAY => {
            let event = (lparam & 0xFFFF) as u32;
            match event {
                // (Not WM_LBUTTONUP, which comes as well: the window would show and hide again.)
                NIN_SELECT | NIN_KEYSELECT => {
                    with_app(|a| if a.visible && unsafe { GetForegroundWindow() } == a.hwnd { a.hide() } else { a.show() });
                }
                WM_CONTEXTMENU | WM_RBUTTONUP => {
                    let (x, y) = ((wparam & 0xFFFF) as i16 as i32, ((wparam >> 16) & 0xFFFF) as i16 as i32);
                    tray_menu(hwnd, x, y);
                }
                _ => {}
            }
            Some(0)
        }
        WM_SHOW => {
            with_app(|a| a.show());
            Some(0)
        }
        WM_QUIT_APP => {
            quit(hwnd);
            Some(0)
        }
        WM_UPDATE => {
            crate::update::on_result(hwnd, wparam, lparam);
            Some(0)
        }
        WM_ICON => {
            if shell::own_icon_loaded(wparam as u32, lparam) {
                with_app(|a| unsafe { InvalidateRect(a.list, std::ptr::null(), 0) });
            }
            Some(0)
        }
        WM_SERVICE => {
            let (install, ok) = (wparam & 1 != 0, wparam & 2 != 0);
            if install && ok {
                // Drives read by listing folders are read again, through their MFT this time.
                let roots = with_app(|a| {
                    a.engine.status().methods.iter().filter(|m| m.1 == searchform::engine::Method::Folders).map(|m| m.0.clone()).collect::<Vec<_>>()
                })
                .unwrap_or_default();
                with_app(|a| {
                    for r in &roots {
                        a.engine.rescan(r);
                    }
                });
                message_box(hwnd, "The fast indexing service is installed. NTFS drives are read through their MFT from now on.", MB_OK | MB_ICONINFORMATION);
            } else if ok {
                message_box(hwnd, "The fast indexing service is removed.", MB_OK | MB_ICONINFORMATION);
            } else {
                message_box(hwnd, "Nothing was changed (Windows didn't allow it, or it failed: see the log).", MB_OK | MB_ICONWARNING);
            }
            Some(0)
        }
        WM_ACTIVATE => {
            let (active, minimized) = (wparam & 0xFFFF != 0, wparam >> 16 & 0xFFFF != 0);
            // The keyboard goes back to where it was: after a question about a file, or a look at another window, someone
            // working in the list goes on there.
            let focus = with_app(|a| {
                if !active {
                    // SAFETY: plain calls.
                    let now = unsafe { GetFocus() };
                    let in_list = now == a.list || unsafe { IsChild(a.list, now) } != 0; // (a name being edited is in it)
                    a.focus = if in_list { a.list } else { a.edit };
                    a.hover(None);
                }
                a.focus
            });
            if let Some(focus) = focus.filter(|_| active && !minimized) {
                // SAFETY: a control of our window.
                unsafe { SetFocus(focus) };
            }
            Some(0)
        }
        WM_CLOSE => {
            let background = with_app(|a| a.settings.run_in_background).unwrap_or(false);
            if background {
                with_app(|a| a.hide());
            } else {
                quit(hwnd);
            }
            Some(0)
        }
        WM_QUERYENDSESSION => Some(1),
        WM_ENDSESSION => {
            if wparam != 0 {
                with_app(|a| {
                    a.remember_window();
                    a.settings.save();
                });
                // Setup asks an app to close this way: then exit in full.
                if lparam as u32 & ENDSESSION_CLOSEAPP != 0 {
                    quit(hwnd);
                } else if let Some(engine) = with_app(|a| a.engine.clone()) {
                    // Windows ends this process once this returns: the index is saved here (a second or two; if it
                    // takes longer, Windows says what it is waiting for).
                    let t = Instant::now();
                    unsafe { ShutdownBlockReasonCreate(hwnd, w!("Saving the index of your files")) };
                    priority::raise();
                    engine.shutdown();
                    win::log(&format!("Windows is shutting down (saved in {:.1?})", t.elapsed()));
                    unsafe { ShutdownBlockReasonDestroy(hwnd) };
                }
            }
            Some(0)
        }
        WM_DPICHANGED => {
            let dpi = (wparam & 0xFFFF) as u32;
            // SAFETY: lparam is the suggested RECT for this message.
            let r = unsafe { &*(lparam as *const RECT) };
            with_app(|a| a.apply_metrics(dpi));
            unsafe { SetWindowPos(hwnd, std::ptr::null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE) };
            Some(0)
        }
        WM_DESTROY => {
            with_app(|a| {
                a.remember_window();
                if a.tray {
                    tray::remove(a.hwnd);
                }
                unsafe { UnregisterHotKey(a.hwnd, HOTKEY_ID) };
            });
            unsafe { PostQuitMessage(0) };
            Some(0)
        }
        m => {
            let tb = with_app(|a| a.taskbar_created).unwrap_or(0);
            if m == tb && tb != 0 {
                // Explorer restarted: the tray icon must be added again.
                with_app(|a| a.tray = tray::add(a.hwnd, a.tray_tip));
                return Some(0);
            }
            None
        }
    }
}

fn on_notify(hwnd: HWND, lparam: LPARAM) -> Option<LRESULT> {
    // SAFETY: WM_NOTIFY carries an NMHDR (or a structure starting with one).
    let h = unsafe { &*(lparam as *const NMHDR) };
    if matches!(h.code, HDN_DIVIDERDBLCLICKW | HDN_DIVIDERDBLCLICKA) {
        // (By way of the list, which gives the column a width of its own first.)
        // SAFETY: NMHEADERW for these codes.
        unsafe { PostMessageW(hwnd, WM_FIT, (*(lparam as *const NMHEADERW)).iItem.max(0) as usize, 0) };
        return None;
    }
    let list = with_app(|a| a.list)?;
    if h.hwndFrom != list {
        return None;
    }
    match h.code {
        NM_CUSTOMDRAW => APP.with(|app| {
            let app = app.try_borrow().ok()?;
            let a = app.as_ref()?;
            let idx = a.engine.index.read().unwrap_or_else(|p| p.into_inner());
            Some(list::custom_draw(&a.painter(&idx), lparam))
        }),
        LVN_GETDISPINFOW => {
            // Screen readers ask for what the columns say.
            // SAFETY: the list view sends NMLVDISPINFOW with this code.
            let info = unsafe { &mut *(lparam as *mut NMLVDISPINFOW) };
            thread_local! { static BUF: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) }; }
            let text = with_app(|a| {
                let id = a.results.ids.get(info.item.iItem as usize)?;
                let idx = a.engine.index.read().unwrap_or_else(|p| p.into_inner());
                if idx.epoch != a.results.epoch || id as usize >= idx.len() {
                    return None;
                }
                Some(list::text(&idx, id, *a.cols.get(info.item.iSubItem.max(0) as usize)?))
            })
            .flatten()
            .unwrap_or_default();
            if info.item.mask & windows_sys::Win32::UI::Controls::LVIF_TEXT != 0 && info.item.cchTextMax > 0 {
                BUF.with(|b| {
                    let mut b = b.borrow_mut();
                    *b = text.encode_utf16().take(info.item.cchTextMax as usize - 1).chain([0]).collect();
                    info.item.pszText = b.as_mut_ptr();
                });
            }
            Some(0)
        }
        // Only when asked for (F2): not on a second, slow click.
        LVN_BEGINLABELEDITW => {
            let Some(path) = with_app(|a| a.renaming.clone()).flatten() else { return Some(1) };
            let name = path.rsplit('\\').next().unwrap_or(&path);
            let dir = with_app(|a| a.kind_of(&path).1).unwrap_or(false);
            let stem = if dir { name } else { name.rsplit_once('.').map_or(name, |(s, _)| if s.is_empty() { name } else { s }) };
            // SAFETY: the edit box the list view just made; the name without its extension is selected.
            unsafe {
                let edit = SendMessageW((*(lparam as *const NMHDR)).hwndFrom, LVM_GETEDITCONTROL, 0, 0);
                PostMessageW(edit as HWND, EM_SETSEL, 0, stem.encode_utf16().count() as isize);
            }
            Some(0)
        }
        LVN_ENDLABELEDITW => {
            // SAFETY: NMLVDISPINFOW for this code.
            renamed(hwnd, unsafe { &*(lparam as *const NMLVDISPINFOW) }.item.pszText);
            Some(0)
        }
        LVN_ODFINDITEMW => Some(-1),
        LVN_COLUMNCLICK => {
            // SAFETY: NMLISTVIEW for this code.
            let col = unsafe { &*(lparam as *const NMLISTVIEW) }.iSubItem.max(0) as usize;
            with_app(|a| {
                if let Some(key) = a.cols.get(col).map(|c| c.sort()) {
                    a.sort_or_turn(key);
                }
            });
            Some(0)
        }
        LVN_ITEMACTIVATE => {
            // SAFETY: NMITEMACTIVATE for this code.
            let column = unsafe { &*(lparam as *const NMITEMACTIVATE) }.iSubItem.max(0) as usize;
            let (paths, on_path) = with_app(|a| (a.selected_paths(), a.cols.get(column) == Some(&list::Col::Path))).unwrap_or_default();
            // (In the Path column: the folder it is in, as in Everything.)
            command(hwnd, if on_path || key_down(VK_CONTROL) { ID_REVEAL } else { ID_OPEN }, &paths);
            Some(0)
        }
        LVN_ITEMCHANGED | LVN_ODSTATECHANGED => {
            with_app(|a| {
                a.selected_size.set(None);
                a.invalidate_status();
            });
            Some(0)
        }
        // Selected rows look different while the keyboard is elsewhere.
        NM_SETFOCUS | NM_KILLFOCUS => {
            // SAFETY: the list.
            unsafe { InvalidateRect(list, std::ptr::null(), 0) };
            None
        }
        LVN_ENDSCROLL => {
            // Another row is under the mouse now.
            let mut pt = POINT::default();
            // SAFETY: plain calls with a point of our own.
            let over = unsafe { GetCursorPos(&mut pt) != 0 && WindowFromPoint(pt) == list && windows_sys::Win32::Graphics::Gdi::ScreenToClient(list, &mut pt) != 0 };
            with_app(|a| {
                a.hover(None);
                a.hover(over.then_some((pt.x, pt.y)));
            });
            None
        }
        LVN_BEGINDRAG => {
            let paths = with_app(|a| a.selected_paths()).unwrap_or_default();
            if !paths.is_empty() {
                shell::drag(hwnd, &paths);
            }
            Some(0)
        }
        NM_CLICK => {
            with_app(|a| a.clicked = Some(Instant::now()));
            None
        }
        // (A right-click comes as WM_CONTEXTMENU next; a menu here would be the first of two.)
        _ => None,
    }
}

/// Shows the window of a SearchForm already running with this text in its search box.
pub fn send_search(hwnd: HWND, text: &str) {
    let w = wide(text);
    let cds = windows_sys::Win32::System::DataExchange::COPYDATASTRUCT { dwData: SEARCH_TEXT, cbData: (w.len() * 2) as u32, lpData: w.as_ptr() as *mut _ };
    // SAFETY: the text outlives the synchronous send, which gives up on a hung window.
    unsafe {
        SendMessageTimeoutW(hwnd, WM_COPYDATA, 0, &cds as *const _ as isize, SMTO_ABORTIFHUNG, 5000, std::ptr::null_mut());
    }
}

/// Command line switches the window cares about.
pub struct Start {
    pub hidden: bool,
    pub search: Option<String>,
    /// Started by the installer after an update: say so.
    pub updated: bool,
}

pub fn run(start: Start) -> i32 {
    // SAFETY: start-up calls on this thread.
    unsafe {
        OleInitialize(std::ptr::null_mut());
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_HOTKEY_CLASS | ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&icc);
    }
    let settings = Settings::load();
    let hinst = unsafe { GetModuleHandleW(std::ptr::null()) };
    let class = wide(&main_class());
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wndproc),
        hInstance: hinst,
        // SAFETY: the exe's icon resource 1.
        hIcon: unsafe { LoadIconW(hinst, std::ptr::without_provenance::<u16>(1)) },
        hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
        lpszClassName: class.as_ptr(),
        ..unsafe { std::mem::zeroed() }
    };
    unsafe { RegisterClassExW(&wc) };
    let (x, y, w, h, maximized) = settings
        .window
        .filter(|&(x, y, w, h, _)| {
            // On a monitor that is still there (not one unplugged since).
            let r = RECT { left: x, top: y, right: x + w, bottom: y + h };
            // SAFETY: plain call.
            !unsafe { windows_sys::Win32::Graphics::Gdi::MonitorFromRect(&r, windows_sys::Win32::Graphics::Gdi::MONITOR_DEFAULTTONULL) }.is_null()
        })
        .unwrap_or((CW_USEDEFAULT, CW_USEDEFAULT, 1000, 640, false));
    let title = wide("SearchForm");
    let (bar, menus) = menu::build();
    // SAFETY: creating our main window (hidden until shown) with its menu bar.
    let hwnd = unsafe {
        CreateWindowExW(0, class.as_ptr(), title.as_ptr(), WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, x, y, w, h, std::ptr::null_mut(), bar, hinst, std::ptr::null())
    };
    if hwnd.is_null() {
        return 1;
    }
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let metrics = Metrics::create(dpi, settings.text_size);
    let theme = Theme::light();

    // The search box.
    let edit = unsafe {
        CreateWindowExW(0, w!("EDIT"), w!(""), WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL as u32, 0, 0, 10, 10, hwnd, 100 as HMENU, hinst, std::ptr::null())
    };
    unsafe {
        SendMessageW(edit, WM_SETFONT, metrics.big as usize, 0);
        SendMessageW(edit, EM_SETCUEBANNER, 1, w!("Search") as isize);
    }

    // The results list.
    let list = unsafe {
        CreateWindowExW(
            0,
            w!("SysListView32"),
            w!(""),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | LVS_REPORT | LVS_OWNERDATA | LVS_EDITLABELS | LVS_SHOWSELALWAYS | LVS_SHAREIMAGELISTS,
            0,
            0,
            10,
            10,
            hwnd,
            101 as HMENU,
            hinst,
            std::ptr::null(),
        )
    };
    list::send(list, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_HEADERDRAGDROP) as isize);
    unsafe { SendMessageW(list, WM_SETFONT, metrics.font as usize, 0) };
    // The system's small icons: their image list also sets a comfortable row height.
    let mut info: SHFILEINFOW = unsafe { std::mem::zeroed() };
    let images = unsafe { SHGetFileInfoW(w!("x.txt"), 0x80, &mut info, std::mem::size_of::<SHFILEINFOW>() as u32, SHGFI_SYSICONINDEX | SHGFI_SMALLICON | 0x10) };
    list::send(list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, images as isize);
    list::set_columns(list, &settings.columns, &metrics);
    let settings_cols: Vec<list::Col> = settings.columns.iter().map(|c| c.0).collect();
    list::apply_theme(list, &theme);

    let notify_hwnd = hwnd as usize;
    let engine = Engine::start(
        settings.index.clone(),
        win::cache_dir().join("index.db"),
        Box::new(move || unsafe {
            PostMessageW(notify_hwnd as HWND, WM_ENGINE, 0, 0);
        }),
    );
    let searcher = spawn_searcher("search", engine.clone(), hwnd);
    let refresher = spawn_searcher("refresh", engine.clone(), hwnd);
    let ipc = settings.everything_ipc.then(|| crate::ipc::start(engine.clone()));
    let edit_brush = unsafe { CreateSolidBrush(theme.panel) };
    let app = App {
        hwnd,
        edit,
        list,
        engine: engine.clone(),
        settings,
        theme,
        metrics,
        results: Results::default(),
        shown: None,
        seq: 0,
        came: 0,
        heavy: false,
        searcher,
        refresher,
        hot: None,
        pressed: None,
        buttons: Vec::new(),
        edit_frame: RECT::default(),
        status: RECT::default(),
        tray: false,
        tray_tip: "SearchForm",
        taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
        visible: false,
        minimized: false,
        stale: true,
        refresh_armed: false,
        focus: edit,
        hot_row: None,
        over: None,
        tip: tip::Tip::new(hwnd),
        selected_size: Default::default(),
        away: Vec::new(),
        clicked: None,
        pending: None,
        renaming: None,
        edit_brush,
        update: None,
        menus,
        cols: settings_cols,
    };
    APP.with(|a| *a.borrow_mut() = Some(app));
    with_app(|a| {
        a.layout();
        let (key, desc) = (a.settings.sort, a.settings.sort_desc);
        a.show_sort(key, desc);
        a.tray = tray::add(hwnd, "SearchForm");
        if !a.tray {
            unsafe { SetTimer(hwnd, TIMER_TRAY, 2000, None) };
        }
        a.register_hotkey();
        if a.settings.on_top {
            a.set_on_top(true);
        }
        unsafe { SetTimer(hwnd, TIMER_STATUS, 1000, None) };
        if let Some(q) = &start.search {
            let w = wide(q);
            unsafe { SetWindowTextW(a.edit, w.as_ptr()) };
        }
    });
    crate::update::schedule(hwnd);
    if start.updated {
        tray::notify(hwnd, "SearchForm updated", &format!("SearchForm is now version {}.", crate::VERSION));
    }
    if start.hidden {
        priority::lower();
    } else {
        with_app(|a| {
            a.show();
            if maximized {
                unsafe { ShowWindow(a.hwnd, SW_MAXIMIZE) };
                a.layout(); // (as in `show`)
            }
        });
    }

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    // SAFETY: the standard message loop.
    unsafe {
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if pre_translate(&msg) {
                continue;
            }
            if options::dialog_message(&msg) {
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    let t = Instant::now();
    if let Some(stop) = ipc {
        stop();
    }
    with_app(|a| a.settings.save());
    // The index is saved now: at the tray's very low I/O priority that can take minutes.
    priority::raise();
    engine.shutdown();
    win::log(&format!("exit (saved in {:.1?})", t.elapsed()));
    crate::update::run_installer();
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use menu::*;

    #[test]
    fn what_keys_do() {
        const NONE: (bool, bool, bool) = (false, false, false);
        const CTRL: (bool, bool, bool) = (true, false, false);
        const SHIFT: (bool, bool, bool) = (false, true, false);
        const ALT: (bool, bool, bool) = (false, false, true);
        const CTRL_SHIFT: (bool, bool, bool) = (true, true, false);
        let key = |c: char| c as u16;
        // The same wherever the keyboard is.
        for at in [Place::SearchBox, Place::List, Place::Window] {
            for (vk, held, what) in [
                (key('1'), CTRL, Do::Sort(SortKey::Name)),
                (key('2'), CTRL, Do::Sort(SortKey::Path)),
                (key('3'), CTRL, Do::Sort(SortKey::Size)),
                (key('4'), CTRL, Do::Sort(SortKey::Ext)),
                (key('6'), CTRL, Do::Sort(SortKey::Mtime)),
                (key('7'), CTRL, Do::Sort(SortKey::Ctime)),
                (key('8'), CTRL, Do::Sort(SortKey::Attr)),
                (key('T'), CTRL, Do::Menu(ON_TOP)),
                (key('H'), CTRL, Do::Recent),
                (VK_UP, ALT, Do::Recent),
                (VK_DOWN, ALT, Do::Recent),
                (key('D'), ALT, Do::SearchBox),
                (key('F'), CTRL, Do::SearchBox),
                (VK_F3, NONE, Do::SearchBox),
                (VK_F5, NONE, Do::Menu(REFRESH)),
                (VK_F1, NONE, Do::Menu(HELP)),
                (VK_F1, CTRL, Do::Menu(ABOUT)),
                (VK_ADD, CTRL, Do::Menu(TEXT_LARGER)),
                (VK_OEM_PLUS, CTRL_SHIFT, Do::Menu(TEXT_LARGER)),
                (VK_OEM_MINUS, CTRL, Do::Menu(TEXT_SMALLER)),
                (key('0'), CTRL, Do::Menu(TEXT_NORMAL)),
                (key('R'), CTRL, Do::Menu(REGEX)),
                (key('W'), CTRL, Do::Menu(CLOSE)),
                (VK_TAB, NONE, Do::Switch),
                (VK_TAB, SHIFT, Do::Switch),
            ] {
                assert_eq!(shortcut(vk, held, at), Some(what), "{vk:#x} {held:?} {at:?}");
            }
            // AltGr types; so do letters alone. Alt+F4 and the menu bar's keys are Windows'.
            for (vk, held) in [(key('Q'), (true, false, true)), (key('2'), (true, false, true)), (key('T'), NONE), (0x73, ALT), (key('F'), ALT), (VK_TAB, ALT), (VK_TAB, CTRL)] {
                assert_eq!(shortcut(vk, held, at), None, "{vk:#x} {held:?} {at:?}");
            }
        }
        // Files in the list, text in the search box.
        for (vk, held, list, search_box) in [
            (key('C'), CTRL, Some(Do::Menu(COPY_FILES)), None),
            (VK_INSERT, CTRL, Some(Do::Menu(COPY_FILES)), None),
            (key('C'), CTRL_SHIFT, Some(Do::Menu(COPY_PATH)), None),
            (key('X'), CTRL, Some(Do::Menu(CUT)), None),
            (key('A'), CTRL, Some(Do::Menu(SELECT_ALL)), Some(Do::SelectText)),
            (VK_DELETE, NONE, Some(Do::Menu(DELETE)), None),
            (VK_DELETE, SHIFT, Some(Do::Menu(DELETE_FOR_GOOD)), None),
            (VK_F2, NONE, Some(Do::Menu(RENAME)), None),
            (VK_RETURN, NONE, Some(Do::Menu(OPEN)), Some(Do::First(ID_OPEN))),
            (VK_RETURN, CTRL, Some(Do::Menu(REVEAL)), Some(Do::First(ID_REVEAL))),
            (VK_RETURN, ALT, Some(Do::Menu(PROPERTIES)), Some(Do::First(ID_PROPERTIES))),
            (VK_ESCAPE, NONE, Some(Do::Back), Some(Do::Escape)),
            (VK_DOWN, NONE, None, Some(Do::IntoList)),
            (VK_BACK, CTRL, None, Some(Do::DeleteWord)),
            (VK_BACK, NONE, None, None),
        ] {
            assert_eq!([Place::List, Place::SearchBox, Place::Window].map(|at| shortcut(vk, held, at)), [list, search_box, None], "{vk:#x} {held:?}");
        }
    }

    #[test]
    fn how_often_it_refreshes() {
        let delay = |ms, threads, front| refresh_delay(Duration::from_millis(ms), threads, front);
        assert_eq!([delay(0, 4, true), delay(20, 4, true), delay(50, 32, true)], [500, 800, 15_000]);
        assert_eq!([delay(5, 4, false), delay(30, 4, false), delay(u64::MAX, 32, false)], [3000, 6000, 60_000]);
        let long = |ms, threads| takes_long(Duration::from_millis(ms), threads);
        assert!(!long(50, 32) && long(70, 32) && !long(90, 4) && long(110, 4));
        // SAFETY: a window of the desktop, which nothing covers for long, and one that shows nowhere.
        let hidden = unsafe { CreateWindowExW(0, w!("STATIC"), w!(""), WS_POPUP, -32000, -32000, 50, 50, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null()) };
        assert!(covered(hidden));
        unsafe { DestroyWindow(hidden) };
    }
}
