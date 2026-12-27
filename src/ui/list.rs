//! The results list: a list view in owner-data mode (it never holds the rows, so ten million results cost
//! nothing), each row painted here from the index: icon, name and folder with the search's matches in bold,
//! size and date.

use regex::bytes::Regex;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_PATH_ELLIPSIS, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DrawTextW,
    ETO_CLIPPED, ExtTextOutW, GetDC, GetTextExtentPoint32W, HDC, ReleaseDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::UI::Controls::{
    CDDS_ITEMPREPAINT, CDDS_PREPAINT, CDRF_DODEFAULT, CDRF_NOTIFYITEMDRAW, CDRF_SKIPDEFAULT, HDF_SORTDOWN, HDF_SORTUP,
    HDI_FORMAT, HDITEMW, HDM_GETITEMW, HDM_SETITEMW, LVCF_FMT, LVCF_TEXT, LVCF_WIDTH, LVCFMT_LEFT, LVCFMT_RIGHT,
    LVCOLUMNW, LVHITTESTINFO, LVIR_BOUNDS, LVIS_FOCUSED, LVIS_SELECTED, LVM_GETCOLUMNWIDTH, LVM_GETCOUNTPERPAGE, LVM_GETHEADER, LVM_GETITEMRECT, LVM_GETITEMSTATE,
    LVM_DELETECOLUMN, LVM_GETCOLUMNORDERARRAY, LVM_GETNEXTITEM, LVM_GETTOPINDEX, LVM_INSERTCOLUMNW, LVM_SETBKCOLOR, LVM_SETTEXTBKCOLOR, LVM_SETTEXTCOLOR,
    LVM_SUBITEMHITTEST, LVNI_SELECTED, NMCUSTOMDRAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, SendMessageW};

use super::shell;
use super::theme::{Metrics, Style, Theme, style_control};
use searchform::index::{Index, NONE, filetime, letters, wtf8_lossy, wtf8_to_wide};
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

/// The row and the column (its index) at a point of the list.
pub fn cell_at(list: HWND, x: i32, y: i32) -> Option<(usize, usize)> {
    let mut h = LVHITTESTINFO { pt: POINT { x, y }, ..Default::default() };
    let row = send(list, LVM_SUBITEMHITTEST, 0, &mut h as *mut LVHITTESTINFO as isize);
    (row >= 0).then_some((row as usize, h.iSubItem.max(0) as usize))
}

/// What a column says about an entry.
pub fn text(idx: &Index, id: u32, col: Col) -> String {
    let (i, dir) = (id as usize, idx.is_dir(id));
    match col {
        Col::Name => wtf8_lossy(idx.name(id)),
        Col::Path => idx.parent_path(id),
        Col::Size if dir && idx.parent[i] == NONE => String::new(),
        Col::Size => format_size(idx.size(id)),
        Col::Ext if dir => String::new(),
        Col::Ext => String::from_utf8_lossy(sort::ext_of(idx.name(id))).to_lowercase(),
        Col::Mtime => format_filetime(filetime(idx.mtime[i])),
        Col::Ctime => format_filetime(filetime(idx.ctime[i])),
        Col::Attr => attr_letters(idx.attr(id)),
    }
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
    pub regexes: &'a [Regex],
    /// The keyboard is in the list.
    pub focused: bool,
    /// The row under the mouse.
    pub hot: Option<usize>,
    /// The drives of the index that aren't there now.
    pub away: &'a [String],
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

/// Marks what the regexes match of a name (in WTF-8, as they are searched with), by its UTF-16 units.
fn mark(name: &[u8], regexes: &[Regex], hits: &mut [bool]) {
    // (One for each character, two for those of four bytes.)
    let units = |s: &[u8]| s.iter().map(|&b| (b & 0xC0 != 0x80) as usize + (b >= 0xF0) as usize).sum::<usize>();
    for m in regexes.iter().flat_map(|re| re.find_iter(name)) {
        if let Some(run) = hits.get_mut(units(&name[..m.start()])..units(&name[..m.end()])) {
            run.fill(true);
        }
    }
}

/// The literal pieces of the search to show in bold: per term, the text between wildcards.
fn needles(highlights: &[Text], path: bool) -> Vec<Vec<char>> {
    let mut out = Vec::new();
    for t in highlights.iter().filter(|t| !t.mods.regex) {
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

/// `text` in runs that are matches or aren't.
fn runs<'a>(text: &'a [u16], hits: &'a [bool]) -> impl Iterator<Item = (&'a [u16], bool)> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let bold = hits.get(at).copied().unwrap_or(false);
        let n = text[at..].iter().enumerate().take_while(|(i, _)| hits.get(at + i).copied().unwrap_or(false) == bold).count();
        at += n;
        (n > 0).then(|| (&text[at - n..at], bold))
    })
}

/// How wide some text is, in the font that is selected.
pub fn extent(hdc: HDC, text: &[u16]) -> i32 {
    let mut size = Default::default();
    // SAFETY: a buffer of the stated length, a struct out-parameter.
    unsafe { GetTextExtentPoint32W(hdc, text.as_ptr(), text.len() as i32, &mut size) };
    size.cx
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
    for (run, bold) in runs(text, hits) {
        if x >= cell.right {
            break;
        }
        // SAFETY: fonts owned by Metrics; text buffers of the stated lengths.
        unsafe {
            SelectObject(hdc, if bold { m.bold } else { m.font });
            SetTextColor(hdc, if bold { hit_color } else { color });
            ExtTextOutW(hdc, x, y, ETO_CLIPPED, cell, run.as_ptr(), run.len() as u32, std::ptr::null());
        }
        x += extent(hdc, run);
    }
    // SAFETY: back to the normal font.
    unsafe { SelectObject(hdc, m.font) };
}

/// The size of a file's icon at 100% scaling, and the space around what is in a cell.
const ICON: i32 = 16;
const PAD: i32 = 6;

/// The cells of a row, from left to right: each with its column's index.
fn cells(p: &Paint, bounds: &RECT) -> Vec<(usize, RECT)> {
    let (pad, mut left) = (p.metrics.px(PAD), bounds.left);
    let cell = |c: usize| {
        let w = send(p.list, LVM_GETCOLUMNWIDTH, c, 0) as i32;
        left += w;
        (c, RECT { left: left - w + pad, top: bounds.top, right: left - pad, bottom: bounds.bottom })
    };
    visual_order(p.list, p.cols.len()).into_iter().map(cell).collect()
}

/// Where the text of a cell goes (a name comes after its icon).
fn text_area(p: &Paint, col: Col, cell: &RECT) -> RECT {
    let left = cell.left + if col == Col::Name { p.metrics.px(ICON) + p.metrics.px(PAD) } else { 0 };
    RECT { left, ..*cell }
}

/// What a cell says, and which of it is part of a match.
fn content(p: &Paint, id: u32, col: Col) -> (Vec<u16>, Vec<bool>) {
    let idx = p.index;
    match col {
        Col::Name => {
            let name = wtf8_to_wide(idx.name(id), false);
            let mut hits = matched(&name, &needles(p.highlights, false));
            mark(idx.name(id), p.regexes, &mut hits);
            (name, hits)
        }
        Col::Path => {
            let mut path = Vec::with_capacity(128);
            if idx.parent[id as usize] != NONE {
                idx.path_into(idx.parent[id as usize], &mut path);
            }
            let path = wtf8_to_wide(&path, false);
            let hits = matched(&path, &needles(p.highlights, true));
            (path, hits)
        }
        _ => (text(idx, id, col).encode_utf16().collect(), Vec::new()),
    }
}

/// The entry a row shows (None: these results are from before the index was laid out anew; a new search is on its way).
fn entry(p: &Paint, row: usize) -> Option<u32> {
    p.ids.get(row).filter(|&id| p.index.epoch == p.epoch && (id as usize) < p.index.len())
}

/// Is an entry on one of the drives that aren't there now?
fn is_away(p: &Paint, id: u32) -> bool {
    !p.away.is_empty() && p.index.root_of(id).is_some_and(|r| p.away.contains(&r.path))
}

fn draw_row(p: &Paint, hdc: HDC, row: usize) {
    let Some(bounds) = row_rect(p.list, row) else { return };
    let state = send(p.list, LVM_GETITEMSTATE, row, (LVIS_SELECTED | LVIS_FOCUSED) as isize) as u32;
    let (t, m, selected) = (p.theme, p.metrics, state & LVIS_SELECTED != 0);
    let back = match (selected, p.focused) {
        (true, true) => t.highlight,
        (true, false) => t.selected,
        _ if p.hot == Some(row) => t.hover,
        _ => t.panel,
    };
    fill(hdc, &bounds, back);
    if state & LVIS_FOCUSED != 0 && p.focused {
        super::frame(hdc, &bounds, if selected { t.fore } else { t.highlight });
    }
    let Some(id) = entry(p, row) else { return };
    let (fore, dim, hit) = match (selected, p.focused) {
        (true, true) => (t.highlight_text, t.highlight_text, t.highlight_text),
        _ if is_away(p, id) => (t.away, t.away, t.matched),
        (true, false) => (t.fore, t.fore, t.matched),
        _ => (t.fore, t.dim, t.matched),
    };
    // SAFETY: plain GDI state on the paint DC.
    unsafe {
        SetBkMode(hdc, TRANSPARENT as i32);
        SelectObject(hdc, m.font);
    }
    for (c, cell) in cells(p, &bounds) {
        if cell.right <= cell.left {
            continue;
        }
        let col = p.cols[c];
        if col == Col::Name {
            let (name, dir) = (p.index.name(id), p.index.is_dir(id));
            let (list, mut index) = shell::icon_for(name, dir);
            if shell::has_own_icon(name, dir) {
                if let Some(own) = shell::own_icon(p.notify, super::WM_ICON, p.epoch & 0xFFFF_FFFF, id, || p.index.path(id)) {
                    index = own;
                }
            }
            shell::draw_icon(list, index, hdc, cell.left, bounds.top + (bounds.bottom - bounds.top - m.px(ICON)) / 2);
        }
        let flags = match col {
            Col::Name => DT_LEFT | DT_END_ELLIPSIS,
            Col::Path => DT_LEFT | DT_PATH_ELLIPSIS,
            Col::Size => DT_RIGHT | DT_END_ELLIPSIS,
            _ => DT_LEFT | DT_END_ELLIPSIS,
        };
        let (text, hits) = content(p, id, col);
        draw_text(hdc, &text_area(p, col, &cell), &text, &hits, m, flags, (if col == Col::Name { fore } else { dim }, hit));
    }
}

/// `f` with a device context of the list to measure text in.
fn measure<T>(p: &Paint, f: impl FnOnce(HDC) -> T) -> T {
    // SAFETY: the list's own device context, given back with the font it had; the fonts are Metrics'.
    unsafe {
        let hdc = GetDC(p.list);
        let old = SelectObject(hdc, p.metrics.font);
        let r = f(hdc);
        SelectObject(hdc, old);
        ReleaseDC(p.list, hdc);
        r
    }
}

/// How wide a cell's text is as it is drawn.
fn text_width(p: &Paint, hdc: HDC, id: u32, col: Col) -> i32 {
    let (text, hits) = content(p, id, col);
    let width = |(run, bold): (&[u16], bool)| {
        // SAFETY: fonts owned by Metrics.
        unsafe { SelectObject(hdc, if bold { p.metrics.bold } else { p.metrics.font }) };
        extent(hdc, run)
    };
    runs(&text, &hits).map(width).sum()
}

/// What a cell says, if that isn't all to be seen, and where it begins.
pub fn cut_off(p: &Paint, row: usize, column: usize) -> Option<(RECT, String)> {
    let (id, col) = (entry(p, row)?, *p.cols.get(column)?);
    let (_, cell) = cells(p, &row_rect(p.list, row)?).into_iter().find(|(c, _)| *c == column)?;
    let area = text_area(p, col, &cell);
    let mut client = RECT::default();
    // SAFETY: the list's window, a struct out-parameter.
    unsafe { GetClientRect(p.list, &mut client) };
    let wide = measure(p, |hdc| text_width(p, hdc, id, col));
    (wide > area.right.min(client.right) - area.left).then(|| (area, text(p.index, id, col)))
}

/// The width at which a column shows all of what the rows in view say there, and its title.
pub fn fitting_width(p: &Paint, column: usize) -> i32 {
    let (Some(&col), m) = (p.cols.get(column), p.metrics) else { return 0 };
    let top = send(p.list, LVM_GETTOPINDEX, 0, 0).max(0) as usize;
    let rows = top..top + send(p.list, LVM_GETCOUNTPERPAGE, 0, 0).max(0) as usize + 1;
    let title: Vec<u16> = col.title().encode_utf16().collect();
    let around = 2 * m.px(PAD) + if col == Col::Name { m.px(ICON) + m.px(PAD) } else { 0 };
    measure(p, |hdc| {
        let title = extent(hdc, &title) + m.px(28); // (and the sort arrow)
        rows.filter_map(|row| entry(p, row)).map(|id| text_width(p, hdc, id, col) + around + 1).fold(title, i32::max)
    })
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
        // What a regex matches (an emoji is two units, and four bytes).
        let regex = |name: &str, pattern: &str| -> String {
            let node = searchform::search::parse(&format!("regex:{pattern}"), Default::default()).unwrap();
            let mut terms = Vec::new();
            node.highlights(&mut terms);
            let mut hits = matched(&name.encode_utf16().collect::<Vec<_>>(), &needles(&terms, false));
            mark(name.as_bytes(), &searchform::search::eval::regexes(&terms), &mut hits);
            hits.iter().map(|&h| if h { '^' } else { ' ' }).collect()
        };
        assert_eq!(regex("IMG_12 (3).jpg", r"\d+"), "    ^^  ^     ");
        assert_eq!(regex("\u{1F600}\u{e9}x\u{1F600}.png", "x.|png$"), "   ^^^ ^^^");
        assert_eq!(regex("abc", "x*"), "   ", "nothing, at every place");
        // Runs of a text, also where fewer marks than characters are given.
        let text: Vec<u16> = "abcde".encode_utf16().collect();
        let list = |hits: &[bool]| runs(&text, hits).map(|(r, bold)| (r.len(), bold)).collect::<Vec<_>>();
        assert_eq!(list(&[true, false, false, true, true]), [(1, true), (2, false), (2, true)]);
        assert_eq!((list(&[]), runs(&[], &[]).count()), (vec![(5, false)], 0));
        assert_eq!(attr_letters(0x10 | 0x2 | 0x4), "HSD");
        assert_eq!(Col::parse("dc"), Some(Col::Ctime));
    }
}
