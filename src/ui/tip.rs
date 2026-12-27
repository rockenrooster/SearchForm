//! The tooltip that shows all of a name or path that doesn't fit in its cell.

use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, HFONT, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect};
use windows_sys::Win32::UI::Controls::{
    TOOLTIPS_CLASSW, TTF_ABSOLUTE, TTF_TRACK, TTM_ADDTOOLW, TTM_ADJUSTRECT, TTM_GETBUBBLESIZE, TTM_SETMAXTIPWIDTH, TTM_TRACKACTIVATE, TTM_TRACKPOSITION, TTM_UPDATETIPTEXTW,
    TTS_ALWAYSTIP, TTS_NOPREFIX, TTTOOLINFOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, WM_SETFONT, WS_EX_TOPMOST, WS_POPUP};

use super::list::send;

pub struct Tip {
    hwnd: HWND,
    owner: HWND,
    /// What it shows now, and for which cell.
    shown: Option<(String, (i32, i32))>,
}

impl Tip {
    pub fn new(owner: HWND) -> Tip {
        // SAFETY: a tooltip control, which its owner takes along when it goes.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST,
                TOOLTIPS_CLASSW,
                std::ptr::null(),
                WS_POPUP | TTS_ALWAYSTIP | TTS_NOPREFIX,
                0,
                0,
                0,
                0,
                owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        let t = Tip { hwnd, owner, shown: None };
        t.tool(TTM_ADDTOOLW, 0, "");
        t
    }

    /// Sends a message about the one tool there is, with this text.
    fn tool(&self, msg: u32, wparam: usize, text: &str) -> isize {
        let mut text: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let mut tool = TTTOOLINFOW { cbSize: std::mem::size_of::<TTTOOLINFOW>() as u32, uFlags: TTF_TRACK | TTF_ABSOLUTE, hwnd: self.owner, uId: 1, lpszText: text.as_mut_ptr(), ..Default::default() };
        send(self.hwnd, msg, wparam, &mut tool as *mut TTTOOLINFOW as isize)
    }

    /// Shows `text` below the cell in which it is cut off (`cell`, on the screen), or above it if there is no room: over
    /// it, it would take the mouse from the list.
    pub fn show(&mut self, text: &str, cell: &RECT, font: HFONT) {
        let what = Some((text.to_string(), (cell.left, cell.top)));
        if self.shown == what {
            return;
        }
        self.shown = what;
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        // SAFETY: plain calls with structs of our own.
        unsafe { GetMonitorInfoW(MonitorFromRect(cell, MONITOR_DEFAULTTONEAREST), &mut mi) };
        let work = mi.rcWork;
        send(self.hwnd, WM_SETFONT, font as usize, 0);
        send(self.hwnd, TTM_SETMAXTIPWIDTH, 0, (work.right - work.left) as isize);
        self.tool(TTM_UPDATETIPTEXTW, 0, text);
        let size = self.tool(TTM_GETBUBBLESIZE, 0, text);
        let (w, h) = (size as u16 as i32, (size >> 16) as u16 as i32);
        // Its text begins where the cell's does.
        let mut r = *cell;
        send(self.hwnd, TTM_ADJUSTRECT, 1, &mut r as *mut RECT as isize);
        let x = r.left.min(work.right - w).max(work.left);
        let y = if cell.bottom + h <= work.bottom { cell.bottom } else { cell.top - h };
        send(self.hwnd, TTM_TRACKPOSITION, 0, (x as u16 as u32 | (y as u16 as u32) << 16) as isize);
        self.tool(TTM_TRACKACTIVATE, 1, text);
    }

    pub fn is_shown(&self) -> bool {
        self.shown.is_some()
    }

    pub fn hide(&mut self) {
        if self.shown.take().is_some() {
            self.tool(TTM_TRACKACTIVATE, 0, "");
        }
    }
}
