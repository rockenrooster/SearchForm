//! Times the same searches in Everything and in SearchForm through Everything's IPC (QUERY2: the way es.exe and
//! launchers ask), so both pay the same request and reply costs.
//!
//!   cargo run --release --example bench -- [runs] [query ...]
//!
//! Everything is found as the instance "1.5a" (or the default instance), SearchForm as "SearchForm".

use std::cell::RefCell;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

thread_local! {
    static REPLY: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

extern "system" fn proc_(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m == WM_COPYDATA {
        let cds = unsafe { &*(l as *const COPYDATASTRUCT) };
        let data = unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) }.to_vec();
        REPLY.with(|r| *r.borrow_mut() = Some(data));
        return 1;
    }
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn find(class: &str) -> Option<HWND> {
    let h = unsafe { FindWindowW(wide(class).as_ptr(), std::ptr::null()) };
    (!h.is_null()).then_some(h)
}

/// One query: (total found, time until the reply arrived).
fn query(target: HWND, me: HWND, text: &str, max: u32) -> Option<(u32, Duration)> {
    // EVERYTHING_IPC_QUERY2: reply hwnd, reply message, flags, offset, max, request flags, sort, text
    let mut q = Vec::new();
    for v in [me as usize as u32, 0x5346_0001, 0, 0, max, 0x1 | 0x2 | 0x10 | 0x40, 1] {
        q.extend_from_slice(&v.to_le_bytes());
    }
    for c in text.encode_utf16().chain([0]) {
        q.extend_from_slice(&c.to_le_bytes());
    }
    REPLY.with(|r| *r.borrow_mut() = None);
    let cds = COPYDATASTRUCT { dwData: 18, cbData: q.len() as u32, lpData: q.as_mut_ptr().cast() };
    let t = Instant::now();
    let ok = unsafe { SendMessageW(target, WM_COPYDATA, me as usize, &cds as *const COPYDATASTRUCT as isize) };
    if ok == 0 {
        return None;
    }
    let deadline = t + Duration::from_secs(30);
    loop {
        if let Some(data) = REPLY.with(|r| r.borrow_mut().take()) {
            let total = u32::from_le_bytes(data[0..4].try_into().ok()?);
            return Some((total, t.elapsed()));
        }
        if Instant::now() > deadline {
            return None;
        }
        unsafe {
            MsgWaitForMultipleObjects(0, std::ptr::null(), 0, 50, QS_ALLINPUT);
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let runs: usize = args.first().and_then(|a| a.parse().ok()).unwrap_or(15);
    let mut queries: Vec<String> = args.iter().skip(1).cloned().collect();
    if queries.is_empty() {
        queries = [
            "notepad", "exe", "*.mp4", "ext:jpg;png", r"windows\system32", "size:>1gb", "dm:today", "foo bar", "a", "",
            "!e", "regex:^[0-9]+\\.txt$", "readme|license", r"C:\Users\ *.lnk", "wfn:desktop.ini", "*abc*def*",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
    }
    let hinst = unsafe { GetModuleHandleW(std::ptr::null()) };
    let class = wide("SearchFormBench");
    let wc = WNDCLASSW { lpfnWndProc: Some(proc_), hInstance: hinst, lpszClassName: class.as_ptr(), ..unsafe { std::mem::zeroed() } };
    unsafe { RegisterClassW(&wc) };
    let me = unsafe { CreateWindowExW(0, class.as_ptr(), class.as_ptr(), 0, 0, 0, 0, 0, std::ptr::null_mut(), std::ptr::null_mut(), hinst, std::ptr::null()) };
    let everything = find("EVERYTHING_TASKBAR_NOTIFICATION_(1.5a)").or_else(|| find("EVERYTHING_TASKBAR_NOTIFICATION"));
    let searchform = find("EVERYTHING_TASKBAR_NOTIFICATION_(SearchForm)");
    println!("Everything: {}   SearchForm: {}   ({runs} runs each, first 100 results, sorted by name)\n", everything.is_some(), searchform.is_some());
    println!("{:<26} {:>12} {:>10} {:>10}   {:>12} {:>10} {:>10}   {:>7}", "query", "Everything", "median", "p90", "SearchForm", "median", "p90", "speedup");
    let stats = |v: &mut Vec<Duration>| {
        v.sort();
        (v[v.len() / 2], v[v.len() * 9 / 10])
    };
    let (mut sum_e, mut sum_s) = (Duration::ZERO, Duration::ZERO);
    for q in &queries {
        let (mut te, mut ts) = (Vec::new(), Vec::new());
        let (mut ne, mut ns) = (0, 0);
        for i in 0..runs + 1 {
            // Alternate, and drop the first run of each (warm-up).
            if let Some((n, t)) = everything.and_then(|e| query(e, me, q, 100)) {
                ne = n;
                if i > 0 {
                    te.push(t);
                }
            }
            if let Some((n, t)) = searchform.and_then(|s| query(s, me, q, 100)) {
                ns = n;
                if i > 0 {
                    ts.push(t);
                }
            }
        }
        let fmt = |d: Duration| format!("{:.2} ms", d.as_secs_f64() * 1000.0);
        let (me_, pe) = if te.is_empty() { (Duration::ZERO, Duration::ZERO) } else { stats(&mut te) };
        let (ms_, ps) = if ts.is_empty() { (Duration::ZERO, Duration::ZERO) } else { stats(&mut ts) };
        sum_e += me_;
        sum_s += ms_;
        let speed = if ms_ > Duration::ZERO { me_.as_secs_f64() / ms_.as_secs_f64() } else { 0.0 };
        println!("{:<26} {:>12} {:>10} {:>10}   {:>12} {:>10} {:>10}   {:>6.1}x", format!("{q:?}"), ne, fmt(me_), fmt(pe), ns, fmt(ms_), fmt(ps), speed);
    }
    println!("\n{:<26} {:>23}   {:>36}   {:>6.1}x", "sum of medians", format!("{:.1} ms", sum_e.as_secs_f64() * 1000.0), format!("{:.1} ms", sum_s.as_secs_f64() * 1000.0), sum_e.as_secs_f64() / sum_s.as_secs_f64().max(1e-9));
}
