//! The notification-area icon. Its messages arrive at the main window as [`WM_TRAY`] (NOTIFYICON_VERSION_4:
//! LOWORD(lparam) is the mouse message, wparam the anchor point).

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NOTIFYICON_VERSION_4,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{IDI_APPLICATION, LoadIconW, WM_APP};

pub const WM_TRAY: u32 = WM_APP + 1;

fn data(hwnd: HWND, tip: &str) -> NOTIFYICONDATAW {
    let mut d: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    d.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    d.hWnd = hwnd;
    d.uID = 1;
    d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
    d.uCallbackMessage = WM_TRAY;
    // SAFETY: the exe's own icon (resource 1), else the stock one.
    d.hIcon = unsafe {
        let icon = LoadIconW(GetModuleHandleW(std::ptr::null()), std::ptr::without_provenance::<u16>(1));
        if icon.is_null() { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) } else { icon }
    };
    for (slot, c) in d.szTip.iter_mut().zip(tip.encode_utf16().take(127)) {
        *slot = c;
    }
    d.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    d
}

/// Adds the icon (again after Explorer restarts). False while the taskbar isn't there yet.
pub fn add(hwnd: HWND, tip: &str) -> bool {
    let d = data(hwnd, tip);
    // SAFETY: a filled-in NOTIFYICONDATAW.
    unsafe { Shell_NotifyIconW(NIM_ADD, &d) != 0 && Shell_NotifyIconW(NIM_SETVERSION, &d) != 0 }
}

pub fn set_tip(hwnd: HWND, tip: &str) {
    let d = data(hwnd, tip);
    // SAFETY: as above.
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &d) };
}

pub fn remove(hwnd: HWND) {
    let d = data(hwnd, "");
    // SAFETY: as above.
    unsafe { Shell_NotifyIconW(NIM_DELETE, &d) };
}

/// A notification from the tray icon (shown once; Windows keeps it in the Action Center).
pub fn notify(hwnd: HWND, title: &str, text: &str) {
    let mut d = data(hwnd, "SearchForm");
    d.uFlags |= NIF_INFO;
    d.dwInfoFlags = NIIF_INFO;
    for (slot, c) in d.szInfoTitle.iter_mut().zip(title.encode_utf16().take(63)) {
        *slot = c;
    }
    for (slot, c) in d.szInfo.iter_mut().zip(text.encode_utf16().take(255)) {
        *slot = c;
    }
    // SAFETY: as above.
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &d) };
}
