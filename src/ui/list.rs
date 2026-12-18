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
    LVM_GETNEXTITEM, LVM_INSERTCOLUMNW, LVM_SETBKCOLOR, LVM_SETCOLUMNWIDTH, LVM_SETTEXTBKCOLOR, LVM_SETTEXTCOLOR,
    LVNI_SELECTED, NMCUSTOMDRAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW;

use super::shell;
use super::theme::{Metrics, Style, Theme, style_control};
use searchform::index::Index;
use searchform::search::Text;
use searchform::win::{format_filetime, format_size};

pub const COLUMNS: [&str; 4] = ["Name", "Path", "Size", "Date Modified"];

pub fn send(h: HWND, msg: u32, w: usize, l: isize) -> isize {
    // SAFETY: plain message send.
    unsafe { SendMessageW(h, msg, w, l) }
}

pub fn add_columns(list: HWND, widths: &[i32; 4], m: &Metrics) {
    for (i, title) in COLUMNS.iter().enumerate() {
        let mut t: Vec<u16> = title.encode_utf16().chain([0]).collect();
        let col = LVCOLUMNW {
            mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
            fmt: if i == 2 { LVCFMT_RIGHT } else { LVCFMT_LEFT },
            cx: m.px(widths[i]),
            pszText: t.as_mut_ptr(),
            ..unsafe { std::mem::zeroed() }
        };
        send(list, LVM_INSERTCOLUMNW, i, &col as *const LVCOLUMNW as isize);
    }
}

pub fn widths(list: HWND, m: &Metrics) -> [i32; 4] {
    let mut out = [0; 4];
    for (i, w) in out.iter_mut().enumerate() {
        let px = send(list, LVM_GETCOLUMNWIDTH, i, 0) as i32;
        *w = (px * 96 + m.dpi as i32 / 2) / m.dpi as i32;
    }
    out
}

pub fn set_widths(list: HWND, widths: &[i32; 4], m: &Metrics) {
    for (i, w) in widths.iter().enumerate() {
        send(list, LVM_SETCOLUMNWIDTH, i, m.px(*w) as isize);
    }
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
pub fn set_sort_arrow(list: HWND, sorted: i32, desc: bool) {
    let header = send(list, LVM_GETHEADER, 0, 0) as HWND;
    for i in 0..COLUMNS.len() {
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

/// Which UTF-16 units of `text` are part of a match of one of `needles` (ASCII case-insensitive).
fn matched(text: &[u16], needles: &[Vec<u16>]) -> Vec<bool> {
    let mut m = vec![false; text.len()];
    let fold = |c: u16| if (b'A' as u16..=b'Z' as u16).contains(&c) { c + 32 } else { c };
    for n in needles {
        if n.is_empty() || n.len() > text.len() {
            continue;
        }
        let mut i = 0;
        while i + n.len() <= text.len() {
            if (0..n.len()).all(|k| fold(text[i + k]) == n[k]) {
                m[i..i + n.len()].iter_mut().for_each(|x| *x = true);
                i += n.len();
            } else {
                i += 1;
            }
        }
    }
    m
}

/// The literal pieces of the search to show in bold: per term, the text between wildcards.
fn needles(highlights: &[Text], path: bool) -> Vec<Vec<u16>> {
    let mut out = Vec::new();
    for t in highlights {
        if t.on_path() != path && !(path && t.text.contains('\\')) {
            continue;
        }
        let parts: Vec<&str> = if path { vec![t.text.as_str()] } else { t.text.split(['*', '?', '\\']).collect() };
        for part in parts {
            let part = part.trim_matches('\\');
            if !part.is_empty() {
                out.push(part.encode_utf16().map(|c| if (b'A' as u16..=b'Z' as u16).contains(&c) { c + 32 } else { c }).collect());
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
    let size = if dir && idx.parent[id as usize] == searchform::index::NONE { String::new() } else { format_size(idx.size[id as usize]) };
    let date = format_filetime(idx.mtime[id as usize]);

    let pad = m.px(6);
    let mut left = bounds.left;
    for col in 0..4 {
        let w = send(p.list, LVM_GETCOLUMNWIDTH, col, 0) as i32;
        let cell = RECT { left: left + pad, top: bounds.top, right: left + w - pad, bottom: bounds.bottom };
        left += w;
        if cell.right <= cell.left {
            continue;
        }
        match col {
            0 => {
                let icon = m.px(16);
                let (list, index) = shell::icon_for(name, dir);
                shell::draw_icon(list, index, hdc, cell.left, bounds.top + (bounds.bottom - bounds.top - icon) / 2);
                let text = RECT { left: cell.left + icon + m.px(6), ..cell };
                let hits = matched(&name_w, &needles(p.highlights, false));
                draw_text(hdc, &text, &name_w, &hits, m, DT_LEFT | DT_END_ELLIPSIS, (fore, hit));
            }
            1 => {
                let hits = matched(&path_w, &needles(p.highlights, true));
                draw_text(hdc, &cell, &path_w, &hits, m, DT_LEFT | DT_PATH_ELLIPSIS, (dim, hit));
            }
            2 => {
                let w: Vec<u16> = size.encode_utf16().collect();
                draw_text(hdc, &cell, &w, &[], m, DT_RIGHT, (dim, hit));
            }
            _ => {
                let w: Vec<u16> = date.encode_utf16().collect();
                draw_text(hdc, &cell, &w, &[], m, DT_LEFT, (dim, hit));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_runs() {
        let text: Vec<u16> = "Notepad.EXE".encode_utf16().collect();
        let hits = matched(&text, &[vec![b'p' as u16, b'a' as u16], ".exe".encode_utf16().collect()]);
        let s: String = hits.iter().map(|&h| if h { '^' } else { ' ' }).collect();
        assert_eq!(s, "    ^^ ^^^^");
    }
}
