//! Colors, fonts and sizes (light only). Sizes are written for 100% scaling and converted per window DPI.

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Gdi::{
    COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, CreateFontIndirectW, CreateSolidBrush, DeleteObject, FW_BOLD, FW_NORMAL,
    GetDC, GetSysColor, GetTextMetricsW, HBRUSH, HFONT, LOGFONTW, ReleaseDC, SelectObject, TEXTMETRICW,
};
use windows_sys::Win32::UI::Controls::SetWindowTheme;
use windows_sys::Win32::UI::HiDpi::SystemParametersInfoForDpi;
use windows_sys::Win32::UI::WindowsAndMessaging::{NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS};
use windows_sys::w;

pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

#[derive(Clone, Copy)]
pub struct Theme {
    pub back: u32,
    pub panel: u32,
    pub fore: u32,
    pub dim: u32,
    pub border: u32,
    pub hover: u32,
    pub highlight: u32,
    pub highlight_text: u32,
    /// Selected rows while the keyboard isn't in the list (with plain text on them).
    pub selected: u32,
    /// Files on drives that aren't there now.
    pub away: u32,
    /// Matched text in results.
    pub matched: u32,
    pub error: u32,
    pub panel_brush: HBRUSH,
}

impl Theme {
    pub fn light() -> Theme {
        let panel = rgb(255, 255, 255);
        // SAFETY: plain calls; the brush is deleted in `destroy`.
        unsafe {
            Theme {
                back: rgb(243, 243, 243),
                panel,
                fore: rgb(20, 20, 20),
                dim: rgb(95, 95, 95),
                border: rgb(204, 204, 204),
                hover: rgb(204, 232, 255),
                highlight: GetSysColor(COLOR_HIGHLIGHT),
                highlight_text: GetSysColor(COLOR_HIGHLIGHTTEXT),
                selected: rgb(213, 213, 213),
                away: rgb(118, 118, 118),
                matched: rgb(0, 90, 180),
                error: rgb(180, 30, 30),
                panel_brush: CreateSolidBrush(panel),
            }
        }
    }

    pub fn destroy(self) {
        // SAFETY: created in `light`, no longer selected anywhere.
        unsafe { DeleteObject(self.panel_brush) };
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// Lists, scroll bars: Explorer's look (rounded selection, hover).
    Explorer,
    /// List headers.
    Header,
}

pub fn style_control(hwnd: HWND, style: Style) {
    let name = match style {
        Style::Explorer => w!("Explorer"),
        Style::Header => w!("ItemsView"),
    };
    // SAFETY: a static NUL-terminated theme name.
    unsafe { SetWindowTheme(hwnd, name, std::ptr::null()) };
}

/// Fonts and sizes at one DPI, with the text larger or smaller than Windows' own as the user likes it.
#[derive(Clone, Copy)]
pub struct Metrics {
    pub dpi: u32,
    /// The size of the text, in percent.
    zoom: i32,
    pub font: HFONT,
    pub bold: HFONT,
    /// The search box's font (a little larger).
    pub big: HFONT,
    pub line: i32,
    pub big_line: i32,
}

impl Metrics {
    pub fn create(dpi: u32, zoom: i32) -> Metrics {
        let dpi = dpi.max(96);
        let mut m: NONCLIENTMETRICSW = unsafe { std::mem::zeroed() };
        m.cbSize = std::mem::size_of::<NONCLIENTMETRICSW>() as u32;
        // SAFETY: the struct and its size.
        let mut base = if unsafe { SystemParametersInfoForDpi(SPI_GETNONCLIENTMETRICS, m.cbSize, (&mut m as *mut NONCLIENTMETRICSW).cast(), 0, dpi) } != 0 {
            m.lfMessageFont
        } else {
            let mut f: LOGFONTW = unsafe { std::mem::zeroed() };
            f.lfHeight = -((9 * dpi as i32 + 36) / 72);
            for (d, s) in f.lfFaceName.iter_mut().zip("Segoe UI".encode_utf16()) {
                *d = s;
            }
            f
        };
        base.lfWeight = FW_NORMAL as i32;
        let make = |tenths: i32, bold: bool| {
            let mut f = base;
            f.lfHeight = (base.lfHeight * tenths * zoom - if base.lfHeight < 0 { 4500 } else { -4500 }) / 9000;
            f.lfWeight = if bold { FW_BOLD as i32 } else { FW_NORMAL as i32 };
            // SAFETY: a filled-in LOGFONTW; deleted in `destroy`.
            unsafe { CreateFontIndirectW(&f) }
        };
        let (font, bold, big) = (make(90, false), make(90, true), make(105, false));
        // SAFETY: the screen DC, released below.
        let screen = unsafe { GetDC(std::ptr::null_mut()) };
        let line = |f: HFONT| {
            let mut t: TEXTMETRICW = unsafe { std::mem::zeroed() };
            unsafe {
                let old = SelectObject(screen, f);
                GetTextMetricsW(screen, &mut t);
                SelectObject(screen, old);
            }
            t.tmHeight.max(1)
        };
        let out = Metrics { dpi, zoom, font, bold, big, line: line(font), big_line: line(big) };
        unsafe { ReleaseDC(std::ptr::null_mut(), screen) };
        out
    }

    pub fn destroy(self) {
        for f in [self.font, self.bold, self.big] {
            // SAFETY: created in `create`; no control uses them any more.
            unsafe { DeleteObject(f) };
        }
    }

    /// A size at 100% scaling, in pixels at this DPI.
    pub fn px(&self, v: i32) -> i32 {
        (v * self.dpi as i32 + 48) / 96
    }

    /// The same for something that holds text, which is wider with larger text.
    pub fn text_px(&self, v: i32) -> i32 {
        self.px(v * self.zoom.max(100) / 100)
    }
}
