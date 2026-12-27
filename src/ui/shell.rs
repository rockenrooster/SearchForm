//! Explorer's side of things: opening, showing in Explorer, the Explorer context menu, dragging files out, the
//! clipboard, the Recycle Bin and file-type icons. Anything the user sees open starts at normal priority.

use std::cell::RefCell;
use std::collections::HashMap;

use windows::Win32::Foundation::{HWND as WHWND, LPARAM as WLPARAM, LRESULT as WLRESULT, POINT as WPOINT, WPARAM as WWPARAM};
use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, IDropSource};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    CMF_EXTENDEDVERBS, CMF_NORMAL, CMIC_MASK_PTINVOKE, CMINVOKECOMMANDINFOEX, IContextMenu,
    IContextMenu3, ILFree, IShellFolder, SHDoDragDrop, SHGetDesktopFolder, SHOpenFolderAndSelectItems,
    SHParseDisplayName,
};
use windows::Win32::UI::WindowsAndMessaging::HMENU as WHMENU;
use windows::core::{Interface, PCWSTR};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData};
use windows_sys::Win32::System::Memory::{GHND, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::UI::Controls::{HIMAGELIST, ILD_TRANSPARENT, ImageList_Draw};
use windows_sys::Win32::UI::Shell::{
    FO_DELETE, FO_RENAME, FOF_ALLOWUNDO, FOF_WANTNUKEWARNING, SEE_MASK_FLAG_NO_UI, SHELLEXECUTEINFOW, SHFILEINFOW, SHFILEOPSTRUCTW, SHFileOperationW,
    SHGFI_SMALLICON, SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW, ShellExecuteExW, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, MB_ICONWARNING, MB_OK, MF_SEPARATOR, MF_STRING, SW_SHOWNORMAL, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenuEx,
};
use windows_sys::w;

use crate::priority;
use searchform::win::wide;

/// A path as Windows takes it: `C:` is a drive here, but the current folder on that drive to Windows.
fn real_path(path: &str) -> String {
    if path.len() == 2 && path.ends_with(':') { format!("{path}\\") } else { path.to_string() }
}

/// Opens a file or folder as a double-click in Explorer would: with its default action, in its own folder (programs
/// and scripts look for their files there), and asking what to open it with if nothing is set for its type. False
/// if it didn't open (the user is told why).
pub fn open(hwnd: HWND, path: &str) -> bool {
    const NO_ASSOCIATION: u32 = 1155;
    const CANCELLED: u32 = 1223;
    let path = real_path(path);
    let file = wide(&path);
    let folder = path.trim_end_matches('\\').rfind('\\').map(|i| wide(&path[..=i]));
    let run = |verb: *const u16| -> u32 {
        let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_FLAG_NO_UI;
        info.hwnd = hwnd;
        info.lpVerb = verb;
        info.lpFile = file.as_ptr();
        info.lpDirectory = folder.as_ref().map_or(std::ptr::null(), |f| f.as_ptr());
        info.nShow = SW_SHOWNORMAL;
        // SAFETY: a filled-in SHELLEXECUTEINFOW with NUL-terminated strings that outlive the call.
        unsafe { if ShellExecuteExW(&mut info) != 0 { 0 } else { windows_sys::Win32::Foundation::GetLastError() } }
    };
    let error = priority::normal_for(|| match run(std::ptr::null()) {
        NO_ASSOCIATION => run(w!("openas")),
        e => e,
    });
    if error != 0 && error != CANCELLED {
        let why = std::io::Error::from_raw_os_error(error as i32);
        super::message_box(hwnd, &format!("{path} couldn't be opened: {why}"), MB_OK | MB_ICONWARNING);
    }
    error == 0
}

/// Shows the file's or folder's Properties.
pub fn properties(path: &str) {
    let p = wide(&real_path(path));
    // SAFETY: as above.
    priority::normal_for(|| unsafe {
        ShellExecuteW(std::ptr::null_mut(), w!("properties"), p.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL);
    });
}

struct Pidl(*mut ITEMIDLIST);

impl Drop for Pidl {
    fn drop(&mut self) {
        // SAFETY: allocated by SHParseDisplayName.
        unsafe { ILFree(Some(self.0)) };
    }
}

fn pidl(path: &str) -> Option<Pidl> {
    let p = wide(&real_path(path));
    let mut out: *mut ITEMIDLIST = std::ptr::null_mut();
    // SAFETY: NUL-terminated path; the PIDL is freed by Pidl's Drop.
    unsafe { SHParseDisplayName(PCWSTR(p.as_ptr()), None, &mut out, 0, None) }.ok()?;
    (!out.is_null()).then_some(Pidl(out))
}

/// Opens the folder holding `path` in Explorer with it selected.
pub fn reveal(path: &str) {
    let Some(item) = pidl(path) else {
        if let Some(i) = path.rfind('\\') {
            open(std::ptr::null_mut(), &path[..i]);
        }
        return;
    };
    // SAFETY: a valid absolute PIDL (no folder: the item's own parent is opened).
    priority::normal_for(|| unsafe {
        let _ = SHOpenFolderAndSelectItems(item.0, None, 0);
    });
}

fn shell_object<T: Interface>(hwnd: HWND, paths: &[String]) -> Option<(T, Vec<Pidl>)> {
    let pidls: Vec<Pidl> = paths.iter().filter_map(|p| pidl(p)).collect();
    if pidls.is_empty() {
        return None;
    }
    let raw: Vec<*const ITEMIDLIST> = pidls.iter().map(|p| p.0 as *const _).collect();
    // SAFETY: absolute PIDLs are relative to the desktop folder, which takes items from any folders.
    let obj = unsafe {
        let desktop: IShellFolder = SHGetDesktopFolder().ok()?;
        desktop.GetUIObjectOf::<T>(WHWND(hwnd), &raw, None).ok()?
    };
    Some((obj, pidls))
}

/// Drags the files out (to Explorer, an editor, a chat...). Returns when the drop is over.
pub fn drag(hwnd: HWND, paths: &[String]) {
    let Some((data, _pidls)) = shell_object::<windows::Win32::System::Com::IDataObject>(hwnd, paths) else { return };
    // SAFETY: a valid data object; a null drop source makes the shell use its own.
    unsafe {
        let _ = SHDoDragDrop(Some(WHWND(hwnd)), &data, None::<&IDropSource>, DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK);
    }
}

thread_local! {
    /// The context menu being shown, so its submenus (Send to, Open with) can draw themselves.
    static MENU: RefCell<Option<IContextMenu3>> = const { RefCell::new(None) };
}

/// Lets an open context menu's own submenus handle their messages (WM_INITMENUPOPUP, WM_DRAWITEM,
/// WM_MEASUREITEM, WM_MENUCHAR).
pub fn menu_message(msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    MENU.with(|m| {
        let m = m.try_borrow().ok()?;
        let cm = m.as_ref()?;
        let mut result = WLRESULT(0);
        // SAFETY: forwarding a menu message to the menu that owns it.
        unsafe { cm.HandleMenuMsg2(msg, WWPARAM(wparam), WLPARAM(lparam), Some(&mut result)) }.ok()?;
        Some(result.0)
    })
}

const SHELL_FIRST: u32 = 1000;
const CMIC_MASK_UNICODE: u32 = 0x4000;

/// Shows Explorer's context menu for `paths` at `pt` (screen), with `ours` on top. Returns the id of one of ours
/// if picked; Explorer's own commands are run here.
pub fn context_menu(hwnd: HWND, paths: &[String], pt: POINT, ours: &[(u32, &str)], extended: bool) -> Option<u32> {
    // SAFETY: a new popup menu, destroyed below.
    let menu = unsafe { CreatePopupMenu() };
    for (id, label) in ours {
        let l = wide(label);
        // SAFETY: NUL-terminated label.
        unsafe { AppendMenuW(menu, MF_STRING, *id as usize, l.as_ptr()) };
    }
    let shell = shell_object::<IContextMenu>(hwnd, paths);
    if let Some((cm, _)) = &shell {
        unsafe {
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            let flags = CMF_NORMAL | if extended { CMF_EXTENDEDVERBS } else { 0 };
            let _ = cm.QueryContextMenu(WHMENU(menu), ours.len() as u32 + 1, SHELL_FIRST, 0x7FFF, flags);
        }
        MENU.with(|m| *m.borrow_mut() = cm.cast::<IContextMenu3>().ok());
    }
    // SAFETY: a modal menu loop on our window.
    let cmd = unsafe { TrackPopupMenuEx(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, hwnd, std::ptr::null()) } as u32;
    MENU.with(|m| *m.borrow_mut() = None);
    let mut picked = None;
    if cmd >= SHELL_FIRST {
        if let Some((cm, _)) = &shell {
            let mut info: CMINVOKECOMMANDINFOEX = unsafe { std::mem::zeroed() };
            info.cbSize = std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32;
            info.fMask = CMIC_MASK_UNICODE | CMIC_MASK_PTINVOKE;
            info.hwnd = WHWND(hwnd);
            info.lpVerb = windows::core::PCSTR((cmd - SHELL_FIRST) as usize as *const u8);
            info.lpVerbW = PCWSTR((cmd - SHELL_FIRST) as usize as *const u16);
            info.nShow = SW_SHOWNORMAL;
            info.ptInvoke = WPOINT { x: pt.x, y: pt.y };
            // SAFETY: a command id from this menu, by ordinal.
            priority::normal_for(|| unsafe {
                let _ = cm.InvokeCommand((&info as *const CMINVOKECOMMANDINFOEX).cast());
            });
        }
    } else if cmd != 0 {
        picked = Some(cmd);
    }
    // SAFETY: created above; the shell's submenus go with it.
    unsafe { DestroyMenu(menu) };
    picked
}

pub fn copy_text(hwnd: HWND, text: &str) -> bool {
    let w: Vec<u16> = text.encode_utf16().chain([0]).collect();
    set_clipboard(hwnd, &[(13 /* CF_UNICODETEXT */, bytes_of(&w))])
}

fn bytes_of(w: &[u16]) -> Vec<u8> {
    w.iter().flat_map(|c| c.to_le_bytes()).collect()
}

/// Puts the files on the clipboard as Explorer's Copy does (paste in Explorer copies them), or its Cut (it moves them).
pub fn copy_files(hwnd: HWND, paths: &[String], cut: bool) -> bool {
    // DROPFILES { pFiles = 20, pt, fNC, fWide = 1 } then a double-NUL-terminated list.
    let mut data = Vec::with_capacity(20 + paths.iter().map(|p| p.len() * 2 + 2).sum::<usize>() + 2);
    data.extend_from_slice(&20u32.to_le_bytes());
    data.extend_from_slice(&[0; 12]);
    data.extend_from_slice(&1u32.to_le_bytes());
    for p in paths {
        data.extend(bytes_of(&wide(p)));
    }
    data.extend_from_slice(&[0, 0]);
    // SAFETY: a NUL-terminated format name.
    let effect = unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) };
    let text: String = paths.join("\r\n");
    let t: Vec<u16> = text.encode_utf16().chain([0]).collect();
    set_clipboard(hwnd, &[(15 /* CF_HDROP */, data), (effect, (1 + cut as u32).to_le_bytes().to_vec()), (13, bytes_of(&t))])
}

fn set_clipboard(hwnd: HWND, formats: &[(u32, Vec<u8>)]) -> bool {
    // SAFETY: the clipboard is opened, filled with moveable global memory it then owns, and closed.
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return false;
        }
        EmptyClipboard();
        for (fmt, bytes) in formats {
            let h = GlobalAlloc(GHND, bytes.len().max(1));
            if h.is_null() {
                continue;
            }
            let p = GlobalLock(h) as *mut u8;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
                GlobalUnlock(h);
                SetClipboardData(*fmt, h);
            }
        }
        CloseClipboard();
    }
    true
}

/// Moves the files to the Recycle Bin, or deletes them `for_good`, after Windows' own question. True if the user went ahead.
pub fn delete(hwnd: HWND, paths: &[String], for_good: bool) -> bool {
    file_operation(hwnd, FO_DELETE, paths, None, !for_good)
}

/// Renames a file or folder as Explorer does (which can undo it); Windows asks if something is in the way.
pub fn rename(hwnd: HWND, from: &str, to: &str) -> bool {
    file_operation(hwnd, FO_RENAME, &[from.to_string()], Some(to), true)
}

/// `undo`: so that Explorer can undo it (what is deleted goes to the Recycle Bin).
fn file_operation(hwnd: HWND, what: u32, paths: &[String], to: Option<&str>, undo: bool) -> bool {
    let list = |paths: &mut dyn Iterator<Item = &str>| -> Vec<u16> { paths.flat_map(|p| p.encode_utf16().chain([0])).chain([0]).collect() };
    let from = list(&mut paths.iter().map(String::as_str));
    let to = to.map(|t| list(&mut [t].into_iter()));
    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.hwnd = hwnd;
    op.wFunc = what;
    op.pFrom = from.as_ptr();
    op.pTo = to.as_ref().map_or(std::ptr::null(), |t| t.as_ptr());
    op.fFlags = if undo { (FOF_ALLOWUNDO | FOF_WANTNUKEWARNING) as u16 } else { 0 };
    // SAFETY: double-NUL-terminated lists; Windows asks for confirmation itself.
    let r = unsafe { SHFileOperationW(&mut op) };
    // What it gives up on without a word: a drive's root, no access, a path it finds too long or not there (any more).
    if matches!(r, 0x2 | 0x3 | 0x74 | 0x78 | 0x79 | 0x7C | 0x81 | 0xB7) {
        let what = if r == 0x78 { "you may not change it" } else { "its path is too long for Windows' own file functions, or it isn't there any more" };
        super::message_box(hwnd, &format!("Windows couldn't do that with\n{}\n\nMost likely {what}.", paths[0]), MB_OK | MB_ICONWARNING);
    }
    r == 0 && op.fAnyOperationsAborted == 0
}

thread_local! {
    static ICONS: RefCell<(HIMAGELIST, HashMap<Vec<u8>, i32>)> = RefCell::new((0, HashMap::new()));
}

/// The system's small icon for a file name (by extension) or a folder, as an index into its image list.
pub fn icon_for(name: &[u8], dir: bool) -> (HIMAGELIST, i32) {
    let key: Vec<u8> = if dir {
        b"<dir>".to_vec()
    } else {
        match memchr::memrchr(b'.', name) {
            Some(i) => name[i..].to_ascii_lowercase(),
            None => Vec::new(),
        }
    };
    ICONS.with(|c| {
        let mut c = c.borrow_mut();
        if let Some(&i) = c.1.get(&key) {
            return (c.0, i);
        }
        let probe = if dir { "folder".to_string() } else { format!("x{}", String::from_utf8_lossy(&key)) };
        let p = wide(&probe);
        let mut info: SHFILEINFOW = unsafe { std::mem::zeroed() };
        // SAFETY: NUL-terminated name; with USEFILEATTRIBUTES nothing is read from disk.
        let list = unsafe {
            SHGetFileInfoW(
                p.as_ptr(),
                if dir { 0x10 } else { 0x80 },
                &mut info,
                std::mem::size_of::<SHFILEINFOW>() as u32,
                SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
            )
        };
        if list != 0 {
            c.0 = list as HIMAGELIST;
        }
        c.1.insert(key, info.iIcon);
        (c.0, info.iIcon)
    })
}

/// Files whose icon is their own (programs, shortcuts, icons), not their type's.
pub fn has_own_icon(name: &[u8], dir: bool) -> bool {
    const OWN: [&[u8]; 9] = [b"exe", b"lnk", b"ico", b"url", b"cpl", b"msc", b"scr", b"appref-ms", b"cur"];
    !dir && memchr::memrchr(b'.', name).is_some_and(|i| OWN.iter().any(|e| e.eq_ignore_ascii_case(&name[i + 1..])))
}

thread_local! {
    /// Own icons by entry id for one index epoch, and the ids already asked for.
    static OWN: RefCell<(u64, HashMap<u32, i32>, std::collections::HashSet<u32>)> = RefCell::new((0, HashMap::new(), Default::default()));
}

/// For the icon thread: (epoch, entry id, NUL-terminated path).
type IconJob = (u64, u32, Vec<u16>);
static LOADER: std::sync::OnceLock<std::sync::Mutex<std::sync::mpsc::Sender<IconJob>>> = std::sync::OnceLock::new();

/// A file's own icon: from the cache, else None (its type's icon is drawn meanwhile) and it is loaded on a
/// background thread, which posts `msg` to `hwnd` (wparam: entry id, lparam: epoch << 32 | icon index).
pub fn own_icon(hwnd: HWND, msg: u32, epoch: u64, id: u32, path: impl FnOnce() -> String) -> Option<i32> {
    OWN.with(|c| {
        let mut c = c.borrow_mut();
        if c.0 != epoch {
            *c = (epoch, HashMap::new(), Default::default());
        }
        if let Some(&i) = c.1.get(&id) {
            return Some(i);
        }
        if c.2.insert(id) {
            let tx = LOADER.get_or_init(|| {
                let (tx, rx) = std::sync::mpsc::channel::<IconJob>();
                let h = hwnd as usize;
                std::thread::spawn(move || {
                    // SAFETY: COM for this thread (some icon handlers need it).
                    unsafe { windows_sys::Win32::System::Com::CoInitializeEx(std::ptr::null(), 2) };
                    while let Ok((epoch, id, path)) = rx.recv() {
                        let mut info: SHFILEINFOW = unsafe { std::mem::zeroed() };
                        // SAFETY: a NUL-terminated path; this reads the file's own icon.
                        let ok = unsafe {
                            SHGetFileInfoW(path.as_ptr(), 0, &mut info, std::mem::size_of::<SHFILEINFOW>() as u32, SHGFI_SYSICONINDEX | SHGFI_SMALLICON)
                        } != 0;
                        if ok {
                            let l = ((epoch as i64) << 32 | (info.iIcon as u32 as i64)) as isize;
                            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(h as HWND, msg, id as usize, l) };
                        }
                    }
                });
                std::sync::Mutex::new(tx)
            });
            let _ = tx.lock().unwrap_or_else(|p| p.into_inner()).send((epoch, id, wide(&path())));
        }
        None
    })
}

/// An own icon arrived from the loader. True if it is for the current epoch (the row should repaint).
pub fn own_icon_loaded(id: u32, lparam: isize) -> bool {
    let (epoch, index) = ((lparam as i64 >> 32) as u64, lparam as u32 as i32);
    OWN.with(|c| {
        let mut c = c.borrow_mut();
        if c.0 != (epoch & 0xFFFF_FFFF) && c.0 != epoch {
            return false;
        }
        c.1.insert(id, index);
        true
    })
}

pub fn draw_icon(list: HIMAGELIST, index: i32, hdc: windows_sys::Win32::Graphics::Gdi::HDC, x: i32, y: i32) {
    if list != 0 {
        // SAFETY: the system image list and an index from it.
        unsafe { ImageList_Draw(list, index, hdc, x, y, ILD_TRANSPARENT) };
    }
}
