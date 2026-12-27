//! Watching a folder tree without a change journal (FAT, exFAT, network shares, folders added by hand):
//! `ReadDirectoryChangesW` on the root, recursive. Each change marks the changed item's folder; an overflowed
//! buffer means changes were missed, so the whole root is listed again.

use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, ERROR_NO_SYSTEM_RESOURCES, ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_ENOUGH_QUOTA, GetLastError, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ACTION_ADDED, FILE_ACTION_RENAMED_NEW_NAME, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_ATTRIBUTES,
    FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetDriveTypeW, OPEN_EXISTING, ReadDirectoryChangesW,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use super::scan::long_path;
use super::volumes::DRIVE_REMOTE;
use crate::win::wide;

pub enum Change {
    /// The watch is on (again): what happened before it isn't seen.
    Started,
    /// These folders' contents changed, and these items were made or moved into their name (full paths; Windows doesn't
    /// tell the two apart here).
    Folders(Vec<String>, Vec<String>),
    /// Changes were lost: list the whole root again.
    Overflow,
}

/// How much Windows keeps until it is asked for: changes that don't fit are lost, and the whole root has to be read
/// again. Over a network (letters mapped to one too) there can't be more than 64 KB.
const LARGE: usize = 1 << 20;
const SMALL: usize = 64 << 10;

fn room(root: &str) -> usize {
    let drive = root.get(..2).filter(|d| d.ends_with(':')).map(|d| wide(&format!("{d}\\")));
    // SAFETY: a NUL-terminated path.
    let local = drive.is_some_and(|d| unsafe { GetDriveTypeW(d.as_ptr()) } != DRIVE_REMOTE);
    if local { LARGE } else { SMALL }
}

/// Watches `root` until `stop` says so. Returns false if the folder couldn't be watched.
pub fn watch(root: &str, stop: &dyn Fn() -> bool, on_change: &dyn Fn(Change)) -> bool {
    watch_with(room(root), root, stop, on_change)
}

/// [`watch`] with a buffer of this `size`, or a small one if Windows refuses it (a link can lead into a network, memory
/// can be short).
fn watch_with(size: usize, root: &str, stop: &dyn Fn() -> bool, on_change: &dyn Fn(Change)) -> bool {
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
    let mut buf = vec![0u32; size / 4];
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE
        | FILE_NOTIFY_CHANGE_ATTRIBUTES
        | FILE_NOTIFY_CHANGE_CREATION;
    let base = root.trim_end_matches('\\').to_string();
    let mut ok = true;
    let (mut started_once, mut answered, mut refused) = (false, false, false);
    // SAFETY: plain call.
    let too_large = || matches!(unsafe { GetLastError() }, ERROR_INVALID_PARAMETER | ERROR_NO_SYSTEM_RESOURCES | ERROR_NOT_ENOUGH_MEMORY | ERROR_NOT_ENOUGH_QUOTA);
    while !stop() {
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = event;
        // SAFETY: the buffer and OVERLAPPED outlive the request (waited for or cancelled below).
        let started = unsafe {
            ReadDirectoryChangesW(h, buf.as_mut_ptr().cast(), (buf.len() * 4) as u32, 1, filter, std::ptr::null_mut(), &mut ov, None)
        };
        if started == 0 {
            (ok, refused) = (false, !answered && too_large());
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
            if stop() {
                // SAFETY: cancel our own request, then wait for it to finish with the buffer.
                unsafe {
                    CancelIoEx(h, &ov);
                    GetOverlappedResult(h, &ov, &mut got, 1);
                }
                break;
            }
        }
        if stop() {
            break;
        }
        // SAFETY: the request has completed.
        if unsafe { GetOverlappedResult(h, &ov, &mut got, 0) } == 0 {
            (ok, refused) = (false, !answered && too_large());
            break;
        }
        answered = true;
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
        // Windows keeps what happens meanwhile, and a drive that is written to all the time is asked ten times a second,
        // not for every change. (A small buffer is full sooner.)
        std::thread::sleep(Duration::from_millis(if size > SMALL { 100 } else { 20 }));
    }
    // SAFETY: opened above.
    unsafe {
        CloseHandle(event);
        CloseHandle(h);
    }
    if refused && size > SMALL {
        if started_once {
            on_change(Change::Overflow); // (it was on for a moment)
        }
        return watch_with(SMALL, root, stop, on_change);
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::time::Instant;

    /// Hundreds of changes at once, while the watcher is busy with the first one: none are lost.
    #[test]
    fn a_burst_fits() {
        assert_eq!((room(r"\\nas\media"), room(r"C:\"), room("C:")), (SMALL, LARGE, LARGE));
        let (dir, t0) = (std::env::temp_dir().join(format!("sf-watch-{}", std::process::id())), Instant::now());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let root = dir.to_string_lossy().into_owned();
        let name = |i: usize| format!("{i:04}{}", "x".repeat(100));
        for size in [LARGE, SMALL] {
            let (seen, lost, t) = (RefCell::new(std::collections::HashSet::new()), std::cell::Cell::new(false), Instant::now());
            let make = |from: usize, to: usize| (from..to).for_each(|i| std::fs::write(dir.join("sub").join(name(i)), b"x").unwrap());
            let done = || lost.get() || seen.borrow().len() == 401;
            let r = watch_with(size, &root, &|| done() || t.elapsed() > Duration::from_secs(60), &|c| match c {
                Change::Started => make(0, 1),
                Change::Folders(folders, fresh) => {
                    if seen.borrow().is_empty() {
                        make(1, 401); // (400 files, 200 bytes and more for each of several changes: over 64 KB)
                    }
                    assert!(folders.iter().all(|f| f.starts_with(&root)));
                    seen.borrow_mut().extend(fresh);
                }
                Change::Overflow => lost.set(true),
            });
            assert_eq!((r, lost.get(), done()), (true, size == SMALL, true), "{size}: {} seen", seen.borrow().len());
            std::fs::remove_dir_all(dir.join("sub")).unwrap();
            std::fs::create_dir_all(dir.join("sub")).unwrap();
        }
        let limit = || t0.elapsed() > Duration::from_secs(120);
        // Over a network (this PC's own, if it lets us, and at once: the first connection can take long) Windows refuses the
        // large one: then it is the small one.
        let share = format!(r"\\localhost\{}$\{}", &root[..1], &root[3..]);
        let (reached, there) = std::sync::mpsc::channel();
        let s2 = share.clone();
        std::thread::spawn(move || reached.send(std::fs::metadata(s2).is_ok()));
        if there.recv_timeout(Duration::from_secs(2)) == Ok(true) {
            let started = std::cell::Cell::new(false);
            assert!(watch_with(LARGE, &share, &|| started.get() || limit(), &|_| started.set(true)) && started.get());
        } else {
            eprintln!("no administrative share, or it takes too long: skipped");
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!watch(&root, &limit, &|_| {}), "no such folder");
    }
}
