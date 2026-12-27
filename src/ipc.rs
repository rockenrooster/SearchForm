//! Everything's IPC, answered by SearchForm, so tools made for Everything (es.exe, launchers, Everything SDK
//! clients such as ib-everything's everything-ipc) can search SearchForm's index.
//!
//! SearchForm answers as the named instance "SearchForm" (`es.exe -instance SearchForm`), and also as the default
//! instance when Everything itself isn't running at start. The protocol: a hidden window of class
//! `EVERYTHING_TASKBAR_NOTIFICATION[_(<instance>)]`; `WM_USER` asks for versions and state, `WM_COPYDATA`
//! carries a query (QUERYW = 2 or QUERY2W = 18) and the reply goes back by `WM_COPYDATA` to the caller's window.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::time::Duration;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use searchform::engine::{Engine, Query};
use searchform::index::sort::{Ids, SortKey};
use searchform::index::{Index, NONE, filetime};
use searchform::search::Mods;
use searchform::win::{self, wide};

const COPYDATA_QUERYW: usize = 2;
const COPYDATA_QUERY2W: usize = 18;

const REQUEST_FILE_NAME: u32 = 0x1;
const REQUEST_PATH: u32 = 0x2;
const REQUEST_FULL_PATH: u32 = 0x4;
const REQUEST_EXTENSION: u32 = 0x8;
const REQUEST_SIZE: u32 = 0x10;
const REQUEST_DATE_CREATED: u32 = 0x20;
const REQUEST_DATE_MODIFIED: u32 = 0x40;
const REQUEST_DATE_ACCESSED: u32 = 0x80;
const REQUEST_ATTRIBUTES: u32 = 0x100;
const REQUEST_FILE_LIST_FILE_NAME: u32 = 0x200;
const REQUEST_RUN_COUNT: u32 = 0x400;
const REQUEST_DATE_RUN: u32 = 0x800;
const REQUEST_DATE_RECENTLY_CHANGED: u32 = 0x1000;
const REQUEST_HIGHLIGHTED_FILE_NAME: u32 = 0x2000;
const REQUEST_HIGHLIGHTED_PATH: u32 = 0x4000;
const REQUEST_HIGHLIGHTED_FULL_PATH: u32 = 0x8000;

const ITEM_FOLDER: u32 = 0x1;
const ITEM_DRIVE: u32 = 0x2;

static ENGINE: std::sync::OnceLock<Arc<Engine>> = std::sync::OnceLock::new();

/// Everything's sort numbers to SearchForm's, and the number of the sort actually used.
fn sort_of(n: u32) -> (SortKey, bool, u32) {
    let desc = n.is_multiple_of(2) && n != 0;
    match n {
        3 | 4 => (SortKey::Path, desc, n),
        5 | 6 => (SortKey::Size, desc, n),
        7..=10 => (SortKey::Ext, desc, if desc { 8 } else { 7 }),
        11 | 12 => (SortKey::Ctime, desc, n),
        13 | 14 => (SortKey::Mtime, desc, n),
        15 | 16 => (SortKey::Attr, desc, n),
        2 => (SortKey::Name, true, 2),
        _ => (SortKey::Name, false, 1),
    }
}

/// Does SearchForm sort by what this number of Everything's says (and not by the nearest it has)?
fn fast_sort(n: LPARAM) -> bool {
    u32::try_from(n).is_ok_and(|n| n != 0 && sort_of(n).2 == n)
}

fn mods_of(flags: u32) -> Mods {
    Mods { case: flags & 1 != 0, whole_word: flags & 2 != 0, path: flags & 4 != 0, regex: flags & 8 != 0, diacritics: flags & 0x10 != 0, ..Mods::default() }
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// A counted string: length in characters, the UTF-16 text, a NUL.
fn push_counted(out: &mut Vec<u8>, s: &[u16]) {
    push_u32(out, s.len() as u32);
    for c in s {
        out.extend_from_slice(&c.to_le_bytes());
    }
    out.extend_from_slice(&[0, 0]);
}

/// Everything marks highlighted text with `*`; a literal `*` is doubled. SearchForm doesn't highlight here.
fn unhighlighted(s: &[u16]) -> Vec<u16> {
    let mut out = Vec::with_capacity(s.len());
    for &c in s {
        out.push(c);
        if c == b'*' as u16 {
            out.push(c);
        }
    }
    out
}

fn name_w(idx: &Index, id: u32) -> Vec<u16> {
    searchform::index::wtf8_to_wide(idx.name(id), false)
}

fn folder_w(idx: &Index, id: u32) -> Vec<u16> {
    let p = idx.parent[id as usize];
    if p == NONE {
        return Vec::new();
    }
    let mut b = Vec::new();
    idx.path_into(p, &mut b);
    searchform::index::wtf8_to_wide(&b, false)
}

fn full_w(idx: &Index, id: u32) -> Vec<u16> {
    let mut b = Vec::new();
    idx.path_into(id, &mut b);
    searchform::index::wtf8_to_wide(&b, false)
}

fn ext_w(idx: &Index, id: u32) -> Vec<u16> {
    if idx.is_dir(id) {
        return Vec::new();
    }
    searchform::index::wtf8_to_wide(searchform::index::sort::ext_of(idx.name(id)), false)
}

fn item_flags(idx: &Index, id: u32) -> u32 {
    let mut f = 0;
    if idx.is_dir(id) {
        f |= ITEM_FOLDER;
    }
    if idx.parent[id as usize] == NONE {
        f |= ITEM_DRIVE;
    }
    f
}

/// EVERYTHING_IPC_LIST2 for a QUERY2.
fn reply2(idx: &Index, ids: &[u32], total: usize, offset: u32, request: u32, sort: u32) -> Vec<u8> {
    let n = ids.len();
    let mut head = Vec::with_capacity(20 + n * 8);
    push_u32(&mut head, total as u32);
    push_u32(&mut head, n as u32);
    push_u32(&mut head, offset);
    push_u32(&mut head, request);
    push_u32(&mut head, sort);
    let mut data = Vec::new();
    let base = 20 + n * 8;
    for &id in ids {
        push_u32(&mut head, item_flags(idx, id));
        push_u32(&mut head, (base + data.len()) as u32);
        let i = id as usize;
        for bit in 0..16 {
            let flag = 1u32 << bit;
            if request & flag == 0 {
                continue;
            }
            match flag {
                REQUEST_FILE_NAME => push_counted(&mut data, &name_w(idx, id)),
                REQUEST_PATH => push_counted(&mut data, &folder_w(idx, id)),
                REQUEST_FULL_PATH => push_counted(&mut data, &full_w(idx, id)),
                REQUEST_EXTENSION => push_counted(&mut data, &ext_w(idx, id)),
                REQUEST_SIZE => push_u64(&mut data, if idx.is_dir(id) && idx.parent[i] == NONE { u64::MAX } else { idx.size(id) }),
                REQUEST_DATE_CREATED => push_u64(&mut data, filetime(idx.ctime[i])),
                REQUEST_DATE_MODIFIED => push_u64(&mut data, filetime(idx.mtime[i])),
                REQUEST_DATE_ACCESSED | REQUEST_DATE_RUN | REQUEST_DATE_RECENTLY_CHANGED => push_u64(&mut data, u64::MAX),
                REQUEST_ATTRIBUTES => push_u32(&mut data, idx.attr(id)),
                REQUEST_FILE_LIST_FILE_NAME => push_counted(&mut data, &[]),
                REQUEST_RUN_COUNT => push_u32(&mut data, 0),
                REQUEST_HIGHLIGHTED_FILE_NAME => push_counted(&mut data, &unhighlighted(&name_w(idx, id))),
                REQUEST_HIGHLIGHTED_PATH => push_counted(&mut data, &unhighlighted(&folder_w(idx, id))),
                REQUEST_HIGHLIGHTED_FULL_PATH => push_counted(&mut data, &unhighlighted(&full_w(idx, id))),
                _ => {}
            }
        }
    }
    head.extend_from_slice(&data);
    head
}

/// EVERYTHING_IPC_LISTW for a (version 1) QUERY: names and folders only.
fn reply1(idx: &Index, ids: &[u32], all: &Ids, offset: u32) -> Vec<u8> {
    let folders_total = all.iter().filter(|&id| idx.is_dir(id)).count() as u32;
    let folders_here = ids.iter().filter(|&&id| idx.is_dir(id)).count() as u32;
    let n = ids.len() as u32;
    let mut head = Vec::new();
    push_u32(&mut head, folders_total);
    push_u32(&mut head, all.len() as u32 - folders_total);
    push_u32(&mut head, all.len() as u32);
    push_u32(&mut head, folders_here);
    push_u32(&mut head, n - folders_here);
    push_u32(&mut head, n);
    push_u32(&mut head, offset);
    let base = 28 + ids.len() * 12;
    let mut data: Vec<u8> = Vec::new();
    for &id in ids {
        let name = name_w(idx, id);
        let folder = folder_w(idx, id);
        push_u32(&mut head, item_flags(idx, id));
        let name_off = base + data.len();
        for c in name.iter().chain(&[0]) {
            data.extend_from_slice(&c.to_le_bytes());
        }
        let path_off = base + data.len();
        for c in folder.iter().chain(&[0]) {
            data.extend_from_slice(&c.to_le_bytes());
        }
        push_u32(&mut head, name_off as u32);
        push_u32(&mut head, path_off as u32);
    }
    head.extend_from_slice(&data);
    head
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).map(|x| u32::from_le_bytes(x.try_into().unwrap())).unwrap_or(0)
}

fn utf16_from(b: &[u8]) -> String {
    let w: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
    String::from_utf16_lossy(&w)
}

fn answer(hwnd: HWND, kind: usize, data: &[u8]) -> bool {
    let Some(engine) = ENGINE.get() else { return false };
    let (reply_hwnd, reply_msg, flags, offset, max, request, sort, text) = match kind {
        COPYDATA_QUERY2W if data.len() >= 30 => (
            u32_at(data, 0),
            u32_at(data, 4),
            u32_at(data, 8),
            u32_at(data, 12),
            u32_at(data, 16),
            u32_at(data, 20),
            u32_at(data, 24),
            utf16_from(&data[28..]),
        ),
        COPYDATA_QUERYW if data.len() >= 22 => (
            u32_at(data, 0),
            u32_at(data, 4),
            u32_at(data, 8),
            u32_at(data, 12),
            u32_at(data, 16),
            REQUEST_FILE_NAME | REQUEST_PATH,
            1,
            utf16_from(&data[20..]),
        ),
        _ => return false,
    };
    let (key, desc, sort_used) = sort_of(sort);
    let q = Query { text, filter: String::new(), mods: mods_of(flags), sort: key, desc, refresh: false };
    let r = engine.search(&q);
    let idx = engine.index.read().unwrap_or_else(|p| p.into_inner());
    // The index was replaced in between (a client asks again). A search that can't be read finds nothing: an error
    // would look to the client as if Everything weren't running.
    if r.error.is_none() && idx.epoch != r.epoch {
        return false;
    }
    let start = (offset as usize).min(r.ids.len());
    let end = if max == u32::MAX { r.ids.len() } else { (start + max as usize).min(r.ids.len()) };
    let page: Vec<u32> = (start..end).filter_map(|i| r.ids.get(i)).collect();
    let reply = if kind == COPYDATA_QUERY2W {
        reply2(&idx, &page, r.ids.len(), offset, request, sort_used)
    } else {
        reply1(&idx, &page, &r.ids, offset)
    };
    drop(idx);
    send(reply_hwnd as usize as HWND, hwnd, reply_msg as usize, &reply, 5000);
    true
}

/// Sends a client its reply. One that hangs is given up on (`patience`: milliseconds): waiting for it would keep this
/// thread, and every other client, for good. (Windows has copied the reply for one that is only slow.)
fn send(to: HWND, from: HWND, msg: usize, reply: &[u8], patience: u32) -> bool {
    let cds = COPYDATASTRUCT { dwData: msg, cbData: reply.len() as u32, lpData: reply.as_ptr() as *mut _ };
    // SAFETY: the reply outlives the synchronous send.
    unsafe { SendMessageTimeoutW(to, WM_COPYDATA, from as usize, &cds as *const COPYDATASTRUCT as isize, SMTO_ABORTIFHUNG, patience, std::ptr::null_mut()) != 0 }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let r = std::panic::catch_unwind(|| match msg {
        WM_USER => Some(match wparam {
            0 => 1,                     // major version
            1 => 4,                     // minor version
            2 => 1,                     // revision
            3 => 1024,                  // build
            5 => 2,                     // target machine: x64
            401 => ENGINE.get().map_or(0, |e| e.status().loaded as LRESULT), // IS_DB_LOADED
            402 | 403 => 0,             // busy / is admin
            404 => 1,                   // is appdata
            410 => fast_sort(lparam) as LRESULT, // IS_FAST_SORT
            411 => match lparam {       // IS_FILE_INFO_INDEXED
                1..=4 | 6 => 1,         // size, folder size, date created, date modified, attributes
                _ => 0,
            },
            _ => 0,
        }),
        WM_COPYDATA => {
            // SAFETY: WM_COPYDATA's lparam is a COPYDATASTRUCT valid for this call.
            let cds = unsafe { &*(lparam as *const COPYDATASTRUCT) };
            let data = if cds.lpData.is_null() { &[][..] } else { unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) } };
            Some(answer(hwnd, cds.dwData, data) as LRESULT)
        }
        _ => None,
    });
    match r {
        Ok(Some(v)) => v,
        Ok(None) => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        Err(_) => {
            win::log("panic while answering an Everything IPC request");
            0
        }
    }
}

/// Starts answering on a thread of its own; the returned function stops it.
pub fn start(engine: Arc<Engine>) -> impl FnOnce() {
    let _ = ENGINE.set(engine);
    let thread_hwnds = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
    let t2 = thread_hwnds.clone();
    let (running, ended) = channel::<()>();
    let _ = std::thread::Builder::new()
        .name("everything ipc".into())
        .spawn(move || {
            let _running = running;
            let hinst = unsafe { GetModuleHandleW(std::ptr::null()) };
            let named = "EVERYTHING_TASKBAR_NOTIFICATION_(SearchForm)";
            let default = "EVERYTHING_TASKBAR_NOTIFICATION";
            // The default instance only while no Everything is running, so the real one is never shadowed.
            let default_free = unsafe { FindWindowW(wide(default).as_ptr(), std::ptr::null()) }.is_null();
            let mut classes = vec![named];
            if default_free {
                classes.push(default);
            }
            for (i, class) in classes.iter().enumerate() {
                let c = wide(class);
                let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst, lpszClassName: c.as_ptr(), ..unsafe { std::mem::zeroed() } };
                // SAFETY: registering and creating a hidden message-handling window on this thread.
                unsafe {
                    RegisterClassW(&wc);
                    let h = CreateWindowExW(0, c.as_ptr(), c.as_ptr(), 0, 0, 0, 0, 0, std::ptr::null_mut(), std::ptr::null_mut(), hinst, std::ptr::null());
                    t2[i].store(h as usize, Ordering::Relaxed);
                }
            }
            // Clients waiting for an Everything to appear are told one did.
            unsafe {
                let m = RegisterWindowMessageW(wide("EVERYTHING_IPC_CREATED").as_ptr());
                SendNotifyMessageW(HWND_BROADCAST, m, 0, 0);
            }
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            // SAFETY: this thread's message loop.
            unsafe {
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                for h in t2.iter() {
                    let h = h.load(Ordering::Relaxed);
                    if h != 0 {
                        DestroyWindow(h as HWND);
                    }
                }
            }
        });
    move || {
        for h in thread_hwnds.iter() {
            let h = h.load(Ordering::Relaxed);
            if h != 0 {
                // SAFETY: ends the IPC thread's loop.
                unsafe { PostMessageW(h as HWND, WM_QUIT, 0, 0) };
            }
        }
        // (Not for long: it may be waiting for a client that hangs, and the index is still to be saved.)
        let _ = ended.recv_timeout(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use searchform::index::{ATTR_DIR, Meta};

    #[test]
    fn query2_reply_layout() {
        let mut idx = Index::new();
        let r = idx.add_root("C:", Meta { attr: ATTR_DIR, ..Default::default() });
        let f = idx.push(r, b"a*b.txt", Meta { size: 42, mtime: 7, ctime: 5, attr: 0x20 });
        let reply = reply2(&idx, &[f], 1, 0, REQUEST_FILE_NAME | REQUEST_PATH | REQUEST_SIZE | REQUEST_HIGHLIGHTED_FILE_NAME, 1);
        assert_eq!(u32_at(&reply, 0), 1);
        assert_eq!(u32_at(&reply, 4), 1);
        assert_eq!(u32_at(&reply, 20), 0); // a file
        let off = u32_at(&reply, 24) as usize;
        assert_eq!(off, 28);
        // name: 7 chars + NUL
        assert_eq!(u32_at(&reply, off), 7);
        let path_at = off + 4 + 16;
        assert_eq!(u32_at(&reply, path_at), 2); // "C:"
        let size_at = path_at + 4 + 6;
        assert_eq!(u64::from_le_bytes(reply[size_at..size_at + 8].try_into().unwrap()), 42);
        // the highlighted name doubles the literal '*'
        assert_eq!(u32_at(&reply, size_at + 8), 8);
    }

    #[test]
    fn query1_counts_folders_and_files() {
        use searchform::index::{Bits, sort};
        let mut idx = Index::new();
        let dir = Meta { attr: ATTR_DIR, ..Default::default() };
        let r = idx.add_root("C:", dir);
        let d = idx.push(r, b"Docs", dir);
        for name in ["a.txt", "b.txt", "c.txt"] {
            idx.push(d, name.as_bytes(), Meta::default());
        }
        let all = sort::ordered(&idx, &Bits::ones(idx.len()), SortKey::Name, false);
        let reply = reply1(&idx, &[d, d + 1], &all, 1);
        // Folders, files and all of them: in the results, then in this part of them, which begins at 1.
        assert_eq!((0..7).map(|i| u32_at(&reply, i * 4)).collect::<Vec<_>>(), [2, 3, 5, 1, 1, 2, 1]);
        assert_eq!((u32_at(&reply, 28), u32_at(&reply, 40)), (ITEM_FOLDER, 0));
        let text = |at: usize| utf16_from(&reply[u32_at(&reply, at) as usize..]);
        assert_eq!([text(32), text(36), text(44), text(48)], ["Docs", "C:", "a.txt", r"C:\Docs"]);
    }

    #[test]
    fn sorts_it_has() {
        let has: Vec<LPARAM> = (-1..30).filter(|&n| fast_sort(n)).collect();
        // Not 9 and 10: by type name, for which the extension stands in.
        assert_eq!(has, [1, 2, 3, 4, 5, 6, 7, 8, 11, 12, 13, 14, 15, 16]);
    }

    /// A client whose window never answers doesn't keep SearchForm.
    #[test]
    fn a_client_that_hangs() {
        let (made, window) = channel();
        let (done, wait) = channel::<()>();
        let client = std::thread::spawn(move || {
            // SAFETY: a message-only window of this thread, which never looks at its messages.
            let h = unsafe { CreateWindowExW(0, wide("STATIC").as_ptr(), std::ptr::null(), 0, 0, 0, 0, 0, HWND_MESSAGE, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null()) };
            made.send(h as usize).unwrap();
            let _ = wait.recv();
            unsafe { DestroyWindow(h) };
        });
        let h = window.recv().unwrap() as HWND;
        let t = std::time::Instant::now();
        assert!(!h.is_null() && !send(h, std::ptr::null_mut(), 0, b"reply", 100));
        assert!(t.elapsed() < Duration::from_secs(30));
        drop(done);
        client.join().unwrap();
    }
}
