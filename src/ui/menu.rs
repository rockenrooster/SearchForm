//! The menu bar, laid out like Everything's (File, Edit, View, Search, Bookmarks, Tools, Help, with its
//! shortcuts).

use windows_sys::Win32::UI::WindowsAndMessaging::*;

use searchform::index::sort::SortKey;
use searchform::win::wide;

pub const OPEN: u32 = 1001;
pub const REVEAL: u32 = 1002;
pub const COPY_PATH: u32 = 1003;
pub const COPY_NAME: u32 = 1004;
pub const EXPORT: u32 = 1005;
pub const CLOSE: u32 = 1006;
pub const EXIT: u32 = 1007;
pub const COPY_FILES: u32 = 1010;
pub const SELECT_ALL: u32 = 1011;
pub const INVERT: u32 = 1012;
pub const DELETE: u32 = 1013;
pub const PROPERTIES: u32 = 1014;
pub const RENAME: u32 = 1015;
pub const CUT: u32 = 1016;
pub const DELETE_FOR_GOOD: u32 = 1017;
pub const SORT: u32 = 1020; // + index into SORTS
pub const ASCENDING: u32 = 1030;
pub const DESCENDING: u32 = 1031;
pub const REFRESH: u32 = 1040;
pub const ON_TOP: u32 = 1041;
pub const TEXT_LARGER: u32 = 1042;
pub const TEXT_SMALLER: u32 = 1043;
pub const TEXT_NORMAL: u32 = 1044;
pub const COLUMN: u32 = 1080; // + index into Col::ALL
pub const CASE: u32 = 1050;
pub const WORD: u32 = 1051;
pub const PATH: u32 = 1052;
pub const REGEX: u32 = 1053;
pub const DIACRITICS: u32 = 1054;
pub const FILTER: u32 = 1060; // + index into FILTERS
pub const CLEAR_HISTORY: u32 = 1070;
pub const HISTORY: u32 = 1100; // + n
pub const ADD_BOOKMARK: u32 = 1200;
pub const BOOKMARK: u32 = 1300; // + n
pub const REMOVE_BOOKMARK: u32 = 1400; // + n
pub const OPTIONS: u32 = 1500;
pub const REBUILD: u32 = 1501;
pub const HELP: u32 = 1510;
pub const UPDATES: u32 = 1511;
pub const ABOUT: u32 = 1512;
pub const INSTALL_UPDATE: u32 = 1513;

pub const SORTS: [SortKey; 7] = [SortKey::Name, SortKey::Path, SortKey::Size, SortKey::Ext, SortKey::Mtime, SortKey::Ctime, SortKey::Attr];
/// The digit that sorts by each, with Ctrl: Everything's.
const SORT_DIGITS: [u8; 7] = [1, 2, 3, 4, 6, 7, 8];

/// The submenus whose items change (rebuilt each time they open).
pub struct Dynamic {
    pub history: HMENU,
    pub bookmarks: HMENU,
    pub remove: HMENU,
    pub help: HMENU,
}

fn item(m: HMENU, id: u32, label: &str) {
    let l = wide(label);
    // SAFETY: a NUL-terminated label on our own menu.
    unsafe { AppendMenuW(m, MF_STRING, id as usize, l.as_ptr()) };
}

fn sep(m: HMENU) {
    // SAFETY: as above.
    unsafe { AppendMenuW(m, MF_SEPARATOR, 0, std::ptr::null()) };
}

fn sub(parent: HMENU, label: &str) -> HMENU {
    // SAFETY: a new popup attached to `parent`, which owns it from then on.
    unsafe {
        let m = CreatePopupMenu();
        let l = wide(label);
        AppendMenuW(parent, MF_POPUP, m as usize, l.as_ptr());
        m
    }
}

/// The menu bar. The window owns it (it is destroyed with the window).
pub fn build() -> (HMENU, Dynamic) {
    // SAFETY: a new menu bar.
    let bar = unsafe { CreateMenu() };
    let file = sub(bar, "&File");
    item(file, OPEN, "&Open\tEnter");
    item(file, REVEAL, "Open &Path\tCtrl+Enter");
    sep(file);
    item(file, COPY_PATH, "Copy &Full Path\tCtrl+Shift+C");
    item(file, COPY_NAME, "Copy &Name");
    sep(file);
    item(file, EXPORT, "&Export…\tCtrl+S");
    sep(file);
    item(file, CLOSE, "&Close\tCtrl+W");
    item(file, EXIT, "E&xit\tCtrl+Q");

    let edit = sub(bar, "&Edit");
    item(edit, CUT, "Cu&t\tCtrl+X");
    item(edit, COPY_FILES, "&Copy\tCtrl+C");
    sep(edit);
    item(edit, SELECT_ALL, "Select &All\tCtrl+A");
    item(edit, INVERT, "&Invert Selection");
    sep(edit);
    item(edit, RENAME, "Rena&me\tF2");
    item(edit, DELETE, "&Delete\tDel");
    item(edit, DELETE_FOR_GOOD, "Delete Permanentl&y\tShift+Del");
    item(edit, PROPERTIES, "P&roperties\tAlt+Enter");

    let view = sub(bar, "&View");
    let columns = sub(view, "&Columns");
    for (i, c) in crate::ui::list::Col::ALL.iter().enumerate().skip(1) {
        item(columns, COLUMN + i as u32, c.title());
    }
    let sort = sub(view, "&Sort by");
    for (i, k) in SORTS.iter().enumerate() {
        item(sort, SORT + i as u32, &format!("{}\tCtrl+{}", k.label(), SORT_DIGITS[i]));
    }
    sep(sort);
    item(sort, ASCENDING, "&Ascending");
    item(sort, DESCENDING, "&Descending");
    let text = sub(view, "&Text Size");
    item(text, TEXT_LARGER, "&Larger\tCtrl++");
    item(text, TEXT_SMALLER, "&Smaller\tCtrl+-");
    item(text, TEXT_NORMAL, "&Normal\tCtrl+0");
    sep(view);
    item(view, ON_TOP, "Always on T&op\tCtrl+T");
    item(view, REFRESH, "&Refresh\tF5");

    let search = sub(bar, "&Search");
    item(search, CASE, "Match &Case\tCtrl+I");
    item(search, WORD, "Match &Whole Word\tCtrl+B");
    item(search, PATH, "Match &Path\tCtrl+U");
    item(search, DIACRITICS, "Match &Diacritics\tCtrl+M");
    item(search, REGEX, "Enable &Regex\tCtrl+R");
    sep(search);
    for (i, (label, _)) in super::FILTERS.iter().enumerate() {
        item(search, FILTER + i as u32, label);
    }
    sep(search);
    let history = sub(search, "Recent &Searches (Ctrl+H)");
    item(search, CLEAR_HISTORY, "C&lear Recent Searches");

    let bookmarks = sub(bar, "&Bookmarks");
    let remove = unsafe { CreatePopupMenu() };

    let tools = sub(bar, "&Tools");
    item(tools, OPTIONS, "&Options…\tCtrl+P");
    item(tools, REBUILD, "&Rebuild the Index");

    let help = sub(bar, "&Help");
    item(help, HELP, "&Search Syntax\tF1");
    item(help, UPDATES, "&Check for Updates");
    sep(help);
    item(help, ABOUT, "&About SearchForm\tCtrl+F1");
    (bar, Dynamic { history, bookmarks, remove, help })
}

fn clear(m: HMENU) {
    // SAFETY: our own menu; removing (not destroying) keeps shared submenus alive.
    unsafe {
        while GetMenuItemCount(m) > 0 {
            RemoveMenu(m, 0, MF_BYPOSITION);
        }
    }
}

pub fn shorten(s: &str) -> String {
    let s = s.replace('&', "&&");
    if s.chars().count() > 60 { format!("{}…", s.chars().take(60).collect::<String>()) } else { s }
}

/// Fills the changing submenus and sets check marks, just before `menu` opens.
pub fn prepare(menu: HMENU, d: &Dynamic, s: &crate::config::Settings, update: Option<&crate::update::UpdateCheckResult>, cols: &[crate::ui::list::Col]) {
    let check = |id: u32, on: bool| unsafe {
        CheckMenuItem(menu, id, MF_BYCOMMAND | if on { MF_CHECKED } else { MF_UNCHECKED });
    };
    let radio = |first: u32, last: u32, on: u32| unsafe {
        CheckMenuRadioItem(menu, first, last, on, MF_BYCOMMAND);
    };
    for (i, c) in crate::ui::list::Col::ALL.iter().enumerate().skip(1) {
        check(COLUMN + i as u32, cols.contains(c));
    }
    check(CASE, s.match_case);
    check(WORD, s.whole_word);
    check(PATH, s.match_path);
    check(DIACRITICS, s.match_diacritics);
    check(REGEX, s.regex);
    check(ON_TOP, s.on_top);
    radio(FILTER, FILTER + super::FILTERS.len() as u32 - 1, FILTER + s.filter.min(super::FILTERS.len() - 1) as u32);
    if let Some(i) = SORTS.iter().position(|k| *k == s.sort) {
        radio(SORT, SORT + SORTS.len() as u32 - 1, SORT + i as u32);
    }
    radio(ASCENDING, DESCENDING, if s.sort_desc { DESCENDING } else { ASCENDING });
    if menu == d.history {
        clear(menu);
        if s.history.is_empty() {
            item(menu, 0, "(none)");
            unsafe { EnableMenuItem(menu, 0, MF_BYPOSITION | MF_GRAYED) };
        }
        for (i, h) in s.history.iter().take(20).enumerate() {
            item(menu, HISTORY + i as u32, &shorten(h));
        }
    }
    if menu == d.bookmarks {
        clear(menu);
        item(menu, ADD_BOOKMARK, "&Add to Bookmarks\tCtrl+D");
        clear(d.remove);
        for (i, (name, _)) in s.bookmarks.iter().take(100).enumerate() {
            item(d.remove, REMOVE_BOOKMARK + i as u32, &shorten(name));
        }
        let l = wide("&Remove");
        // SAFETY: re-attaching our own submenu.
        unsafe { AppendMenuW(menu, MF_POPUP | if s.bookmarks.is_empty() { MF_GRAYED } else { 0 }, d.remove as usize, l.as_ptr()) };
        if !s.bookmarks.is_empty() {
            sep(menu);
        }
        for (i, (name, _)) in s.bookmarks.iter().take(100).enumerate() {
            item(menu, BOOKMARK + i as u32, &shorten(name));
        }
    }
    if menu == d.help {
        // An update the check found gets its own item.
        unsafe { RemoveMenu(menu, INSTALL_UPDATE, MF_BYCOMMAND) };
        if let Some(u) = update.filter(|u| u.can_download) {
            let label = format!("&Install Update {}", u.latest_version.map(|v| v.to_string()).unwrap_or_default());
            let l = wide(&label);
            unsafe { InsertMenuW(menu, 2, MF_BYPOSITION | MF_STRING, INSTALL_UPDATE as usize, l.as_ptr()) };
        }
    }
}
