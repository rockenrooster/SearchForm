//! Watching a folder tree without a change journal (FAT, exFAT, network shares, folders added by hand):
//! `ReadDirectoryChangesW` on the root, recursive. Each change marks the changed item's folder; an overflowed
//! buffer means changes were missed, so the whole root is listed again.

use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ACTION_ADDED, FILE_ACTION_RENAMED_NEW_NAME, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_ATTRIBUTES,
    FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING, ReadDirectoryChangesW,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use super::scan::long_path;

pub enum Change {
    /// The watch is on (again): what happened before it isn't seen.
    Started,
    /// These folders' contents changed, and these items were made or moved into their name (full paths; Windows doesn't
    /// tell the two apart here).
    Folders(Vec<String>, Vec<String>),
    /// Changes were lost: list the whole root again.
    Overflow,
}

/// Watches `root` until `stop` is set. Returns false if the folder couldn't be watched.
pub fn watch(root: &str, stop: &AtomicBool, on_change: &dyn Fn(Change)) -> bool {
    let path = long_path(root.as_bytes());
    // SAFETY: NUL-terminated path; closed below.
    let h = unsafe {
        CreateFileW(
            path.as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return false;
    }
    // SAFETY: an unnamed manual-reset event, closed below.
    let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    let mut buf = vec![0u32; 64 * 1024 / 4];
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE
        | FILE_NOTIFY_CHANGE_ATTRIBUTES
        | FILE_NOTIFY_CHANGE_CREATION;
    let base = root.trim_end_matches('\\').to_string();
    let mut ok = true;
    let mut started_once = false;
    while !stop.load(Ordering::Relaxed) {
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = event;
        // SAFETY: the buffer and OVERLAPPED outlive the request (waited for or cancelled below).
        let started = unsafe {
            ReadDirectoryChangesW(h, buf.as_mut_ptr().cast(), (buf.len() * 4) as u32, 1, filter, std::ptr::null_mut(), &mut ov, None)
        };
        if started == 0 {
            ok = false;
            break;
        }
        if !started_once {
            started_once = true;
            on_change(Change::Started);
        }
        let mut got = 0u32;
        loop {
            // SAFETY: waiting on our own event.
            if unsafe { WaitForSingleObject(event, 1000) } == WAIT_OBJECT_0 {
                break;
            }
            if stop.load(Ordering::Relaxed) {
                // SAFETY: cancel our own request, then wait for it to finish with the buffer.
                unsafe {
                    CancelIoEx(h, &ov);
                    GetOverlappedResult(h, &ov, &mut got, 1);
                }
                break;
            }
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        // SAFETY: the request has completed.
        if unsafe { GetOverlappedResult(h, &ov, &mut got, 0) } == 0 {
            ok = false;
            break;
        }
        if got == 0 {
            on_change(Change::Overflow);
            continue;
        }
        // SAFETY: the system wrote a FILE_NOTIFY_INFORMATION chain of `got` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, got as usize) };
        let (mut folders, mut fresh) = (Vec::new(), Vec::new());
        let mut off = 0usize;
        while off + 12 <= bytes.len() {
            let next = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
            let action = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap());
            let len = u32::from_le_bytes(bytes[off + 8..off + 12].try_into().unwrap()) as usize;
            if off + 12 + len > bytes.len() {
                break;
            }
            let name: Vec<u16> = bytes[off + 12..off + 12 + len].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            let rel = String::from_utf16_lossy(&name);
            if action == FILE_ACTION_ADDED || action == FILE_ACTION_RENAMED_NEW_NAME {
                fresh.push(format!("{base}\\{rel}"));
            }
            let parent = match rel.rfind('\\') {
                Some(i) => format!("{base}\\{}", &rel[..i]),
                None => base.clone(),
            };
            folders.push(parent);
            if next == 0 {
                break;
            }
            off += next;
        }
        folders.sort();
        folders.dedup();
        on_change(Change::Folders(folders, fresh));
    }
    // SAFETY: opened above.
    unsafe {
        CloseHandle(event);
        CloseHandle(h);
    }
    ok
}
