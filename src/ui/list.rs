//! The results list: a list view in owner-data mode (it never holds the rows, so ten million results cost
//! nothing), each row painted here from the index: icon, name and folder with the search's matches in bold,
//! size and date.

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_PATH_ELLIPSIS, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DrawTextW,
    ETO_CLIPPED, ExtTextOutW, GetTextExtentPoint32W, HDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::UI::Controls::{
    CDDS_ITEMPREPAINT, CDDS_PREPAINT, CDRF_DODEFAULT, CDRF_NOTIFYITEMDRAW, CDRF_SKIPDEFAULT, HDF_SORTDOWN, HDF_SORTUP,
    HDI_FORMAT, HDITEMW, HDM_GETITEMW, HDM_SETITEMW, LVCF_FMT, LVCF_TEXT, LVCF_WIDTH, LVCFMT_LEFT, LVCFMT_RIGHT,
    LVCOLUMNW, LVIR_BOUNDS, LVIS_SELECTED, LVM_GETCOLUMNWIDTH, LVM_GETHEADER, LVM_GETITEMRECT, LVM_GETITEMSTATE,
    LVM_DELETECOLUMN, LVM_GETCOLUMNORDERARRAY, LVM_GETNEXTITEM, LVM_INSERTCOLUMNW, LVM_SETBKCOLOR, LVM_SETTEXTBKCOLOR, LVM_SETTEXTCOLOR,
    LVNI_SELECTED, NMCUSTOMDRAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW;

use super::shell;
use super::theme::{Metrics, Style, Theme, style_control};
use searchform::index::{Index, filetime, letters};
use searchform::index::sort::{self, SortKey};
use searchform::search::Text;
use searchform::win::{format_filetime, format_size};

/// A results column. Name is always there and always first; the others come and go (View > Columns, or a
/// right-click on the header), as in Everything.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Col {
    Name,
    Path,
    Size,
    Ext,
    Mtime,
    Ctime,
    Attr,
}

impl Col {
    pub const ALL: [Col; 7] = [Col::Name, Col::Path, Col::Size, Col::Ext, Col::Mtime, Col::Ctime, Col::Attr];

    pub fn title(self) -> &'static str {
        match self {
            Col::Name => "Name",
            Col::Path => "Path",
            Col::Size => "Size",
            Col::Ext => "Extension",
            Col::Mtime => "Date Modified",
            Col::Ctime => "Date Created",
            Col::Attr => "Attributes",
        }
    }

    /// The name in settings.ini.
    pub fn key(self) -> &'static str {
        match self {
            Col::Name => "name",
            Col::Path => "path",
            Col::Size => "size",
            Col::Ext => "ext",
            Col::Mtime => "dm",
            Col::Ctime => "dc",
            Col::Attr => "attr",
        }
    }

    pub fn parse(s: &str) -> Option<Col> {
        Col::ALL.into_iter().find(|c| c.key() == s.trim())
    }

    pub fn sort(self) -> SortKey {
        match self {
            Col::Name => SortKey::Name,
            Col::Path => SortKey::Path,
            Col::Size => SortKey::Size,
            Col::Ext => SortKey::Ext,
            Col::Mtime => SortKey::Mtime,
            Col::Ctime => SortKey::Ctime,
            Col::Attr => SortKey::Attr,
        }
    }

    /// Width at 100% scaling.
    pub fn width(self) -> i32 {
        match self {
            Col::Name => 260,
            Col::Path => 420,
            Col::Size | Col::Ext => 90,
            Col::Mtime | Col::Ctime => 140,
            Col::Attr => 80,
        }
    }
}

pub fn send(h: HWND, msg: u32, w: usize, l: isize) -> isize {
    // SAFETY: plain message send.
    unsafe { SendMessageW(h, msg, w, l) }
}

/// Replaces the list's columns with `cols` (kind and width at 100% scaling), in that order.
pub fn set_columns(list: HWND, cols: &[(Col, i32)], m: &Metrics) {
    while send(list, LVM_DELETECOLUMN, 0, 0) != 0 {}
    for (i, (c, width)) in cols.iter().enumerate() {
        let mut t: Vec<u16> = c.title().encode_utf16().chain([0]).collect();
        let col = LVCOLUMNW {
            mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
            fmt: if *c == Col::Size { LVCFMT_RIGHT } else { LVCFMT_LEFT },
            cx: m.px(*width),
            pszText: t.as_mut_ptr(),
            ..unsafe { std::mem::zeroed() }
        };
        send(list, LVM_INSERTCOLUMNW, i, &col as *const LVCOLUMNW as isize);
    }
}

/// Column indexes in the order they show (the header lets them be dragged around).
pub fn visual_order(list: HWND, n: usize) -> Vec<usize> {
    let mut order = vec![0i32; n];
    if n == 0 || send(list, LVM_GETCOLUMNORDERARRAY, n, order.as_mut_ptr() as isize) == 0 {
        return (0..n).collect();
    }
    order.into_iter().map(|i| (i.max(0) as usize).min(n - 1)).collect()
}

/// The columns as they show now (order and widths at 100% scaling), for saving.
pub fn current(list: HWND, cols: &[Col], m: &Metrics) -> Vec<(Col, i32)> {
    visual_order(list, cols.len())
        .into_iter()
        .map(|i| {
            let px = send(list, LVM_GETCOLUMNWIDTH, i, 0) as i32;
            (cols[i], ((px * 96 + m.dpi as i32 / 2) / m.dpi as i32).max(30))
        })
        .collect()
}

pub fn apply_theme(list: HWND, theme: &Theme) {
    style_control(list, Style::Explorer);
    let header = send(list, LVM_GETHEADER, 0, 0) as HWND;
    style_control(header, Style::Header);
    send(list, LVM_SETBKCOLOR, 0, theme.panel as isize);
    send(list, LVM_SETTEXTBKCOLOR, 0, theme.panel as isize);
    send(list, LVM_SETTEXTCOLOR, 0, theme.fore as isize);
}

/// The sort arrow on the column `sorted` (-1 for none).
pub fn set_sort_arrow(list: HWND, count: usize, sorted: i32, desc: bool) {
    let header = send(list, LVM_GETHEADER, 0, 0) as HWND;
    for i in 0..count {
        let mut item: HDITEMW = unsafe { std::mem::zeroed() };
        item.mask = HDI_FORMAT;
        if send(header, HDM_GETITEMW, i, &mut item as *mut HDITEMW as isize) == 0 {
            continue;
        }
        item.fmt &= !(HDF_SORTUP | HDF_SORTDOWN);
        if i as i32 == sorted {
            item.fmt |= if desc { HDF_SORTDOWN } else { HDF_SORTUP };
        }
        send(header, HDM_SETITEMW, i, &item as *const HDITEMW as isize);
    }
}

/// Rows currently selected, in order.
pub fn selected_rows(list: HWND) -> Vec<usize> {
    let mut rows = Vec::new();
    let mut i = -1isize;
    loop {
        i = send(list, LVM_GETNEXTITEM, i as usize, LVNI_SELECTED as isize);
        if i < 0 {
            return rows;
        }
        rows.push(i as usize);
    }
}

fn row_rect(list: HWND, row: usize) -> Option<RECT> {
    let mut r = RECT { left: LVIR_BOUNDS as i32, top: 0, right: 0, bottom: 0 };
    (send(list, LVM_GETITEMRECT, row, &mut r as *mut RECT as isize) != 0).then_some(r)
}

/// What the painter needs from the app for one paint.
pub struct Paint<'a> {
    pub list: HWND,
    /// Where loaded icons are announced.
    pub notify: HWND,
    pub cols: &'a [Col],
    pub ids: &'a searchform::index::sort::Ids,
    pub epoch: u64,
    pub highlights: &'a [Text],
    pub theme: &'a Theme,
    pub metrics: &'a Metrics,
    pub index: &'a Index,
}

pub fn custom_draw(p: &Paint, lparam: LPARAM) -> LRESULT {
    // SAFETY: NM_CUSTOMDRAW from a list view carries an NMLVCUSTOMDRAW, which starts with NMCUSTOMDRAW.
    let cd = unsafe { &*(lparam as *const NMCUSTOMDRAW) };
    match cd.dwDrawStage {
        CDDS_PREPAINT => CDRF_NOTIFYITEMDRAW as LRESULT,
        CDDS_ITEMPREPAINT => {
            draw_row(p, cd.hdc, cd.dwItemSpec);
            CDRF_SKIPDEFAULT as LRESULT
        }
        _ => CDRF_DODEFAULT as LRESULT,
    }
}

fn fill(hdc: HDC, r: &RECT, color: u32) {
    // SAFETY: an opaque empty text output fills the rectangle (no brush needed).
    unsafe {
        windows_sys::Win32::Graphics::Gdi::SetBkColor(hdc, color);
        ExtTextOutW(hdc, 0, 0, windows_sys::Win32::Graphics::Gdi::ETO_OPAQUE, r, std::ptr::null(), 0, std::ptr::null());
    }
}

/// The characters `text` is matched by (small letters, those that count as others as these), and for each which unit
/// of `text` it comes from.
fn folded(text: &[u16]) -> (Vec<char>, Vec<usize>) {
    let mut out = (Vec::with_capacity(text.len()), Vec::with_capacity(text.len()));
    for (i, &u) in text.iter().enumerate() {
        // (Half of a surrogate pair is kept apart from every other one.)
        let own = char::from_u32(u as u32).or(char::from_u32(0xF_0000 | u as u32)).unwrap_or_default();
        let same = letters::same(u as u32).map_or_else(|| own.to_string(), str::to_string);
        for c in same.chars().flat_map(char::to_lowercase) {
            out.0.push(c);
            out.1.push(i);
        }
    }
    out
}

/// Which UTF-16 units of `text` are part of a match of one of `needles`.
fn matched(text: &[u16], needles: &[Vec<char>]) -> Vec<bool> {
    let mut m = vec![false; text.len()];
    if needles.is_empty() {
        return m;
    }
    let (chars, from) = folded(text);
    for n in needles {
        let mut i = 0;
        while i + n.len() <= chars.len() {
            if chars[i..i + n.len()] == n[..] {
                from[i..i + n.len()].iter().for_each(|&u| m[u] = true);
                i += n.len();
            } else {
                i += 1;
            }
        }
    }
    m
}

/// The literal pieces of the search to show in bold: per term, the text between wildcards.
fn needles(highlights: &[Text], path: bool) -> Vec<Vec<char>> {
    let mut out = Vec::new();
    for t in highlights {
        if t.on_path() != path && !(path && t.text.contains('\\')) {
            continue;
        }
        let parts: Vec<&str> = if path { vec![t.text.as_str()] } else { t.text.split(['*', '?', '\\']).collect() };
        for part in parts {
            let part = folded(&part.trim_matches('\\').encode_utf16().collect::<Vec<_>>()).0;
            if !part.is_empty() {
                out.push(part);
            }
        }
    }
    out
}

/// Draws `text` in `cell`, with matched runs in bold; plain cells get an ellipsis when cut.
fn draw_text(hdc: HDC, cell: &RECT, text: &[u16], hits: &[bool], m: &Metrics, plain_flags: u32, (color, hit_color): (u32, u32)) {
    // DrawTextW reads the string even when told it is empty, and an empty slice's pointer points at nothing.
    if text.is_empty() {
        return;
    }
    if !hits.iter().any(|&h| h) {
        let mut r = *cell;
        // SAFETY: a UTF-16 buffer of the stated length.
        unsafe {
            SetTextColor(hdc, color);
            DrawTextW(hdc, text.as_ptr(), text.len() as i32, &mut r, plain_flags | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);
        }
        return;
    }
    let y = cell.top + (cell.bottom - cell.top - m.line) / 2;
    let mut x = cell.left;
    let mut i = 0;
    while i < text.len() && x < cell.right {
        let bold = hits[i];
        let mut j = i;
        while j < text.len() && hits[j] == bold {
            j += 1;
        }
        let run = &text[i..j];
        // SAFETY: fonts owned by Metrics; text buffers of the stated lengths.
        unsafe {
            SelectObject(hdc, if bold { m.bold } else { m.font });
            SetTextColor(hdc, if bold { hit_color } else { color });
            let mut size = std::mem::zeroed();
            GetTextExtentPoint32W(hdc, run.as_ptr(), run.len() as i32, &mut size);
            ExtTextOutW(hdc, x, y, ETO_CLIPPED, cell, run.as_ptr(), run.len() as u32, std::ptr::null());
            x += size.cx;
        }
        i = j;
    }
    // SAFETY: back to the normal font.
    unsafe { SelectObject(hdc, m.font) };
}

fn draw_row(p: &Paint, hdc: HDC, row: usize) {
    let Some(bounds) = row_rect(p.list, row) else { return };
    let selected = send(p.list, LVM_GETITEMSTATE, row, LVIS_SELECTED as isize) as u32 & LVIS_SELECTED != 0;
    let back = if selected { p.theme.highlight } else { p.theme.panel };
    fill(hdc, &bounds, back);
    let Some(id) = p.ids.get(row) else { return };
    if p.index.epoch != p.epoch || id as usize >= p.index.len() {
        return; // results from before the index was renumbered: a new search is on its way
    }
    let idx = p.index;
    let m = p.metrics;
    let (fore, dim, hit) = if selected {
        (p.theme.highlight_text, p.theme.highlight_text, p.theme.highlight_text)
    } else {
        (p.theme.fore, p.theme.dim, p.theme.matched)
    };
    // SAFETY: plain GDI state on the paint DC.
    unsafe {
        SetBkMode(hdc, TRANSPARENT as i32);
        SelectObject(hdc, m.font);
    }
    let dir = idx.is_dir(id);
    let name = idx.name(id);
    let name_w: Vec<u16> = searchform::index::wtf8_to_wide(name, false);
    let mut path_b = Vec::with_capacity(128);
    let parent = idx.parent[id as usize];
    if parent != searchform::index::NONE {
        idx.path_into(parent, &mut path_b);
    }
    let path_w = searchform::index::wtf8_to_wide(&path_b, false);
    let i = id as usize;
    let pad = m.px(6);
    let mut left = bounds.left;
    for c in visual_order(p.list, p.cols.len()) {
        let w = send(p.list, LVM_GETCOLUMNWIDTH, c, 0) as i32;
        let cell = RECT { left: left + pad, top: bounds.top, right: left + w - pad, bottom: bounds.bottom };
        left += w;
        if cell.right <= cell.left {
            continue;
        }
        let plain = |s: String, flags: u32| {
            let w: Vec<u16> = s.encode_utf16().collect();
            draw_text(hdc, &cell, &w, &[], m, flags, (dim, hit));
        };
        match p.cols[c] {
            Col::Name => {
                let icon = m.px(16);
                let (list, mut index) = shell::icon_for(name, dir);
                if shell::has_own_icon(name, dir) {
                    if let Some(own) = shell::own_icon(p.notify, super::WM_ICON, p.epoch & 0xFFFF_FFFF, id, || idx.path(id)) {
                        index = own;
                    }
                }
                shell::draw_icon(list, index, hdc, cell.left, bounds.top + (bounds.bottom - bounds.top - icon) / 2);
                let text = RECT { left: cell.left + icon + m.px(6), ..cell };
                let hits = matched(&name_w, &needles(p.highlights, false));
                draw_text(hdc, &text, &name_w, &hits, m, DT_LEFT | DT_END_ELLIPSIS, (fore, hit));
            }
            Col::Path => {
                let hits = matched(&path_w, &needles(p.highlights, true));
                draw_text(hdc, &cell, &path_w, &hits, m, DT_LEFT | DT_PATH_ELLIPSIS, (dim, hit));
            }
            Col::Size => {
                let root = dir && idx.parent[i] == searchform::index::NONE;
                plain(if root { String::new() } else { format_size(idx.size(id)) }, DT_RIGHT);
            }
            Col::Ext => plain(if dir { String::new() } else { String::from_utf8_lossy(sort::ext_of(name)).to_lowercase() }, DT_LEFT),
            Col::Mtime => plain(format_filetime(filetime(idx.mtime[i])), DT_LEFT),
            Col::Ctime => plain(format_filetime(filetime(idx.ctime[i])), DT_LEFT),
            Col::Attr => plain(attr_letters(idx.attr(id)), DT_LEFT),
        }
    }
}

/// Attributes as Everything shows them: R H S D A C E ... for the bits that are set.
pub fn attr_letters(a: u32) -> String {
    [(0x1, 'R'), (0x2, 'H'), (0x4, 'S'), (0x10, 'D'), (0x20, 'A'), (0x100, 'T'), (0x200, 'P'), (0x400, 'L'), (0x800, 'C'), (0x1000, 'O'), (0x2000, 'I'), (0x4000, 'E')]
        .iter()
        .filter(|(bit, _)| a & bit != 0)
        .map(|(_, c)| *c)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_runs() {
        let marks = |text: &str, search: &str| -> String {
            let node = searchform::search::parse(search, Default::default()).unwrap();
            let mut terms = Vec::new();
            node.highlights(&mut terms);
            matched(&text.encode_utf16().collect::<Vec<_>>(), &needles(&terms, false)).iter().map(|&h| if h { '^' } else { ' ' }).collect()
        };
        assert_eq!(marks("Notepad.EXE", "pa .exe"), "    ^^ ^^^^");
        assert_eq!(marks("\u{dc}ber die Stra\u{df}e", "uber strasse"), "^^^^     ^^^^^^");
        assert_eq!(marks("caf\u{e9}s", "\u{c9}*"), "   ^ ");
        assert_eq!(attr_letters(0x10 | 0x2 | 0x4), "HSD");
        assert_eq!(Col::parse("dc"), Some(Col::Ctime));
    }
}
