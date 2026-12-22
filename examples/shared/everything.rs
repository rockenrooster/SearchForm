//! A client of Everything's IPC (QUERY2, the way es.exe and launchers ask), for the examples that compare with it.
#![allow(dead_code)] // each example uses some of it

use std::cell::RefCell;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const REQUEST_FULL_PATH: u32 = 0x4;
pub const SORT_NAME: u32 = 1;

thread_local! {
    static REPLY: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m == WM_COPYDATA {
        // SAFETY: WM_COPYDATA's lparam is a COPYDATASTRUCT valid for this call.
        let cds = unsafe { &*(l as *const COPYDATASTRUCT) };
        let data = unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) }.to_vec();
        REPLY.with(|r| *r.borrow_mut() = Some(data));
        return 1;
    }
    // SAFETY: plain call.
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

pub fn find(class: &str) -> Option<HWND> {
    // SAFETY: a NUL-terminated class name.
    let h = unsafe { FindWindowW(wide(class).as_ptr(), std::ptr::null()) };
    (!h.is_null()).then_some(h)
}

/// The window of that class that belongs to process `pid`: a test instance beside the installed SearchForm.
pub fn find_in(class: &str, pid: u32) -> Option<HWND> {
    let class = wide(class);
    let next = |after: HWND| {
        // SAFETY: a NUL-terminated class name.
        let h = unsafe { FindWindowExW(std::ptr::null_mut(), after, class.as_ptr(), std::ptr::null()) };
        (!h.is_null()).then_some(h)
    };
    std::iter::successors(next(std::ptr::null_mut()), |&h| next(h)).find(|&h| {
        let mut of = 0;
        // SAFETY: plain call.
        unsafe { GetWindowThreadProcessId(h, &mut of) };
        of == pid
    })
}

/// The window Everything answers on: version 1.5a's instance, else the default one (unless SearchForm, which takes
/// that name when no Everything is running, has it).
pub fn everything() -> Option<HWND> {
    let process = |h: HWND| {
        let mut pid = 0;
        // SAFETY: plain call.
        unsafe { GetWindowThreadProcessId(h, &mut pid) };
        pid
    };
    let ours = find("EVERYTHING_TASKBAR_NOTIFICATION_(SearchForm)").map(process);
    find("EVERYTHING_TASKBAR_NOTIFICATION_(1.5a)").or_else(|| find("EVERYTHING_TASKBAR_NOTIFICATION").filter(|&h| Some(process(h)) != ours))
}

pub struct Client(HWND);

impl Client {
    pub fn new() -> Client {
        let class = wide("SearchFormExample");
        // SAFETY: a hidden window of this thread, for the replies.
        unsafe {
            let hinst = GetModuleHandleW(std::ptr::null());
            let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst, lpszClassName: class.as_ptr(), ..std::mem::zeroed() };
            RegisterClassW(&wc);
            Client(CreateWindowExW(0, class.as_ptr(), class.as_ptr(), 0, 0, 0, 0, 0, std::ptr::null_mut(), std::ptr::null_mut(), hinst, std::ptr::null()))
        }
    }

    /// One query's reply (EVERYTHING_IPC_LIST2). `flags`: 1 match case, 2 whole words, 4 path, 8 regex, 16 diacritics.
    pub fn query(&self, target: HWND, text: &str, flags: u32, max: u32, request: u32, sort: u32) -> Option<Vec<u8>> {
        // EVERYTHING_IPC_QUERY2: reply hwnd, reply message, flags, offset, max, request flags, sort, text
        let mut q = Vec::new();
        for v in [self.0 as usize as u32, 0x5346_0001, flags, 0, max, request, sort] {
            q.extend_from_slice(&v.to_le_bytes());
        }
        for c in text.encode_utf16().chain([0]) {
            q.extend_from_slice(&c.to_le_bytes());
        }
        REPLY.with(|r| *r.borrow_mut() = None);
        let cds = COPYDATASTRUCT { dwData: 18, cbData: q.len() as u32, lpData: q.as_mut_ptr().cast() };
        // SAFETY: the request outlives the synchronous send.
        if unsafe { SendMessageW(target, WM_COPYDATA, self.0 as usize, &cds as *const COPYDATASTRUCT as isize) } == 0 {
            return None;
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Some(data) = REPLY.with(|r| r.borrow_mut().take()) {
                return Some(data);
            }
            // SAFETY: this thread's message loop.
            unsafe {
                MsgWaitForMultipleObjects(0, std::ptr::null(), 0, 50, QS_ALLINPUT);
                let mut msg: MSG = std::mem::zeroed();
                while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
        None
    }
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).map_or(0, |x| u32::from_le_bytes(x.try_into().unwrap()))
}

/// Results found in all (not only those in this reply).
pub fn total(reply: &[u8]) -> u32 {
    u32_at(reply, 0)
}

/// The full paths in a reply to a query that asked for [`REQUEST_FULL_PATH`] alone.
pub fn full_paths(reply: &[u8]) -> Vec<String> {
    let n = u32_at(reply, 4) as usize;
    (0..n)
        .filter_map(|i| {
            let at = u32_at(reply, 20 + 8 * i + 4) as usize;
            let len = u32_at(reply, at) as usize;
            let text = reply.get(at + 4..at + 4 + 2 * len)?;
            Some(String::from_utf16_lossy(&text.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()))
        })
        .collect()
}
