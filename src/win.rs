//! Small Windows helpers: strings, folders, the log, the clock, the registry.

use std::io::Write;
use std::path::PathBuf;

use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::Globalization::{GetLocaleInfoEx, LOCALE_IDATE, LOCALE_IFIRSTDAYOFWEEK};
use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetSystemTimeAsFileTime};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime, TzSpecificLocalTimeToSystemTime};

use crate::search::values::{Clock, utc_midnight};

/// NUL-terminated UTF-16.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn from_wide(w: &[u16]) -> String {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..end])
}

/// The settings folder: `%APPDATA%\SearchForm` (or `SEARCHFORM_DATA`, for test instances).
pub fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("SEARCHFORM_DATA") {
        return PathBuf::from(d);
    }
    std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("SearchForm")
}

/// Part of the instance's names (its mutex, its window class): nothing for the real one, its data folder for a test
/// instance, which can so run beside an installed SearchForm.
pub fn instance() -> String {
    std::env::var("SEARCHFORM_DATA").map(|d| format!(".{}", d.replace(['\\', '/', ':'], "_"))).unwrap_or_default()
}

/// The index database's folder: `%LOCALAPPDATA%\SearchForm` (machine-specific, not roamed).
pub fn cache_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("SEARCHFORM_DATA") {
        return PathBuf::from(d);
    }
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("SearchForm")
}

pub fn exe_path() -> PathBuf {
    std::env::current_exe().unwrap_or_default()
}

/// Is this a test run? A test build of this library, or a test of the program, which uses a normal build of it (its
/// exe is in cargo's `deps` folder).
fn testing() -> bool {
    static TESTING: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TESTING.get_or_init(|| {
        cfg!(test) || std::env::current_exe().is_ok_and(|p| p.parent().and_then(|d| d.file_name()).is_some_and(|d| d == "deps"))
    })
}

/// Appends a line to `searchform.log` (kept under 512 KB). Never fails loudly. Tests log nothing (they would write
/// into the real log).
pub fn log(msg: &str) {
    if testing() {
        return;
    }
    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("searchform.log");
    if std::fs::metadata(&path).map(|m| m.len() > 512 * 1024).unwrap_or(false) {
        let _ = std::fs::rename(&path, dir.join("searchform.old.log"));
    }
    let t = local_now();
    // One write per line, so lines from several threads don't interleave.
    let line = format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02} {msg}\n", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(line.as_bytes());
    }
}

pub fn install_panic_log() {
    std::panic::set_hook(Box::new(|info| log(&format!("panic: {info}"))));
}

fn local_now() -> SYSTEMTIME {
    // SAFETY: plain call filling a struct.
    unsafe {
        let mut t: SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    }
}

/// Lowest CPU, I/O and memory priority for the calling thread (background work: loading, sorting, indexing),
/// whatever the process's own priority is.
pub fn background_thread() {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
    // SAFETY: the pseudo-handle of the calling thread.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
}

/// Undoes [`background_thread`]: someone waits for what this thread does now.
pub fn foreground_thread() {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_END};
    // SAFETY: the pseudo-handle of the calling thread.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END) };
}

/// Two low-priority threads for background parallel work (keeping sort orders, parsing an MFT), so it never
/// takes every core of a PC someone is using. Searches use the full pool: they are short and asked for.
pub fn background_pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .thread_name(|i| format!("background {i}"))
            .start_handler(|_| background_thread())
            .build()
            .expect("background pool")
    })
}

/// Four threads for searches that the window makes by itself: nobody waits for those, and waking every thread of a large
/// PC for each costs more than it brings. (Not at the lowest priority: someone's next search waits until one is done.)
pub fn refresh_pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| rayon::ThreadPoolBuilder::new().num_threads(4).thread_name(|i| format!("refresh {i}")).build().expect("refresh pool"))
}

/// This process's private memory (commit), in MB.
pub fn private_mb() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c: PROCESS_MEMORY_COUNTERS_EX = unsafe { std::mem::zeroed() };
    c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    // SAFETY: a struct out-parameter of the stated size.
    unsafe { GetProcessMemoryInfo(GetCurrentProcess(), (&mut c as *mut PROCESS_MEMORY_COUNTERS_EX).cast(), c.cb) };
    (c.PrivateUsage >> 20) as u64
}

pub fn now_filetime() -> u64 {
    // SAFETY: plain call filling a struct.
    unsafe {
        let mut ft: FILETIME = std::mem::zeroed();
        GetSystemTimeAsFileTime(&mut ft);
        (ft.dwHighDateTime as u64) << 32 | ft.dwLowDateTime as u64
    }
}

fn locale_number(kind: u32) -> Option<u32> {
    let mut buf = [0u16; 8];
    // SAFETY: the buffer's length is passed; a null locale name means the user's locale.
    let n = unsafe { GetLocaleInfoEx(std::ptr::null(), kind, buf.as_mut_ptr(), buf.len() as i32) };
    if n <= 0 {
        return None;
    }
    from_wide(&buf).trim().parse().ok()
}

/// Local midnight of a date as FILETIME (UTC), through this PC's time zone rules for that date.
fn local_midnight(y: i64, m: u32, d: u32) -> u64 {
    let local = SYSTEMTIME {
        wYear: y.clamp(1601, 30827) as u16,
        wMonth: m as u16,
        wDayOfWeek: 0,
        wDay: d as u16,
        wHour: 0,
        wMinute: 0,
        wSecond: 0,
        wMilliseconds: 0,
    };
    // SAFETY: plain calls on stack structs; a null time zone means the current one.
    unsafe {
        let mut utc: SYSTEMTIME = std::mem::zeroed();
        let mut ft: FILETIME = std::mem::zeroed();
        if TzSpecificLocalTimeToSystemTime(std::ptr::null(), &local, &mut utc) != 0 && SystemTimeToFileTime(&utc, &mut ft) != 0 {
            return (ft.dwHighDateTime as u64) << 32 | ft.dwLowDateTime as u64;
        }
    }
    utc_midnight(y, m, d)
}

pub fn clock() -> Clock {
    let t = local_now();
    Clock {
        today: (t.wYear as i64, t.wMonth as u32, t.wDay as u32),
        now: now_filetime(),
        first_day_of_week: locale_number(LOCALE_IFIRSTDAYOFWEEK).unwrap_or(6).min(6),
        date_order: locale_number(LOCALE_IDATE).unwrap_or(0).min(2) as u8,
        midnight: local_midnight,
    }
}

/// A FILETIME as local `YYYY-MM-DD HH:MM` (empty for 0).
pub fn format_filetime(ft: u64) -> String {
    if ft == 0 {
        return String::new();
    }
    let f = FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 };
    // SAFETY: plain calls on stack structs.
    unsafe {
        let mut utc: SYSTEMTIME = std::mem::zeroed();
        let mut local: SYSTEMTIME = std::mem::zeroed();
        if FileTimeToSystemTime(&f, &mut utc) == 0 || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0 {
            return String::new();
        }
        format!("{:04}-{:02}-{:02} {:02}:{:02}", local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute)
    }
}

/// `1,234,567`
pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Explorer-style size: `12 KB`, `3.4 MB` (KB rounds up, as Explorer's do).
pub fn format_size(n: u64) -> String {
    const KB: f64 = 1024.0;
    let f = n as f64;
    if n < 1024 * 1024 {
        format!("{} KB", thousands(n.div_ceil(1024)))
    } else if f < KB * KB * KB {
        format!("{:.1} MB", f / (KB * KB))
    } else if f < KB * KB * KB * KB {
        format!("{:.2} GB", f / (KB * KB * KB))
    } else {
        format!("{:.2} TB", f / (KB * KB * KB * KB))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting() {
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(thousands(12), "12");
        assert_eq!(format_size(0), "0 KB");
        assert_eq!(format_size(1), "1 KB");
        assert_eq!(format_size(5 * 1024 * 1024), "5.0 MB");
        let c = clock();
        assert!(c.today.0 >= 2024);
        assert!(!format_filetime(now_filetime()).is_empty());
    }
}
