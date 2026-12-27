//! Reading folders: one folder at a time ([`list_dir`]) and whole trees in parallel ([`walk`]).
//!
//! Listing goes through `GetFileInformationByHandleEx(FileFullDirectoryInfo)` with a large buffer: one call
//! returns hundreds of entries with their sizes, dates and attributes, so no file is ever opened. Junctions and
//! symbolic links are listed but never followed (as with an MFT read).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{FILE_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_FOR_BACKUP_INTENT, FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE, INVALID_HANDLE_VALUE, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, RtlNtStatusToDosError, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FULL_DIR_INFO, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FileBasicInfo, FileFullDirectoryInfo, GetFileInformationByHandleEx, OPEN_EXISTING, SYNCHRONIZE,
};

use crate::index::{ATTR_DIR, ATTR_REPARSE, Index, Meta, NONE, cmp_name, push_wtf8, wtf8_to_wide};

const ERROR_NO_MORE_FILES: u32 = 18;

/// One folder's entries: names (WTF-8, back to back) and what goes with each.
#[derive(Default, Debug)]
pub struct Listing {
    pub names: Vec<u8>,
    pub items: Vec<Item>,
}

#[derive(Clone, Copy, Debug)]
pub struct Item {
    pub name_start: u32,
    pub name_len: u32,
    pub meta: Meta,
    /// For a folder that was walked: the job (listing) holding its entries.
    pub child: u32,
    /// A junction or symbolic link (see [`is_link`]): listed, not walked into.
    pub link: bool,
}

impl Listing {
    pub fn name(&self, it: &Item) -> &[u8] {
        &self.names[it.name_start as usize..(it.name_start + it.name_len) as usize]
    }
}

/// `\\?\C:\x`: the long-path form, so no length limit and no name rewriting applies.
pub fn long_path(path: &[u8]) -> Vec<u16> {
    let mut p: Vec<u8> = Vec::with_capacity(path.len() + 8);
    if path.starts_with(b"\\\\?\\") {
        p.extend_from_slice(path);
    } else if path.starts_with(b"\\\\") {
        p.extend_from_slice(b"\\\\?\\UNC\\");
        p.extend_from_slice(&path[2..]);
    } else {
        p.extend_from_slice(b"\\\\?\\");
        p.extend_from_slice(path);
    }
    // A bare drive (C:) needs its root's backslash to name the folder rather than the volume.
    if p.last() != Some(&b'\\') && p.ends_with(b":") {
        p.push(b'\\');
    }
    wtf8_to_wide(&p, true)
}

/// Lists one folder, as [`list_dir`] does, with its own dates and attributes (None if the service listed it).
pub fn list_folder(path: &[u8], buf: &mut Vec<u64>) -> std::io::Result<(Listing, Option<Meta>)> {
    let mut own = None;
    let listing = list_with(path, buf, |h| own = own_meta(h))?;
    Ok((listing, own))
}

/// Lists one folder (`path` is WTF-8). `buf` is reused between calls. A folder this user may not open is listed by the
/// SearchForm service, if that is installed.
pub fn list_dir(path: &[u8], buf: &mut Vec<u64>) -> std::io::Result<Listing> {
    list_with(path, buf, |_| ())
}

fn list_with(path: &[u8], buf: &mut Vec<u64>, opened: impl FnOnce(HANDLE)) -> std::io::Result<Listing> {
    let own = open_dir(path).and_then(|h| {
        opened(h);
        entries(h, buf)
    });
    own.or_else(|e| match e.raw_os_error() {
        Some(x) if x == ERROR_ACCESS_DENIED as i32 => super::mft::list_via_service(path).map_err(|_| e),
        _ => Err(e),
    })
}

fn open_dir(path: &[u8]) -> std::io::Result<HANDLE> {
    let wide = long_path(path);
    // SAFETY: a NUL-terminated path.
    let h = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE { Err(std::io::Error::last_os_error()) } else { Ok(h) }
}

/// For the service: lists a folder by its path on a local volume (`\Users\x` on `C:` or `\\?\Volume{guid}\`). No link or
/// junction on the way is followed: whoever asked could have pointed it at another computer.
pub fn list_on_volume(volume: &str, folder: &str) -> std::io::Result<Listing> {
    let root = open_dir(volume.as_bytes())?;
    let name: Vec<u16> = folder.trim_matches('\\').encode_utf16().collect();
    if name.is_empty() {
        return entries(root, &mut Vec::new());
    }
    if name.len() > 32_000 {
        // SAFETY: opened above.
        unsafe { CloseHandle(root) };
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let bytes = (name.len() * 2) as u16;
    let name = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: name.as_ptr().cast_mut() };
    let what = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: root,
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        SecurityDescriptor: std::ptr::null(),
        SecurityQualityOfService: std::ptr::null(),
    };
    let mut h: HANDLE = std::ptr::null_mut();
    // SAFETY: the name outlives the call; `h` is closed by `entries`.
    let status = unsafe {
        let mut done = std::mem::zeroed();
        let status = NtCreateFile(
            &mut h,
            FILE_LIST_DIRECTORY | SYNCHRONIZE,
            &what,
            &mut done,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_FOR_BACKUP_INTENT,
            std::ptr::null(),
            0,
        );
        CloseHandle(root);
        status
    };
    if status < 0 {
        // SAFETY: plain call.
        return Err(std::io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32));
    }
    entries(h, &mut Vec::new())
}

/// What is in an open folder, which is then closed.
fn entries(h: HANDLE, buf: &mut Vec<u64>) -> std::io::Result<Listing> {
    if buf.len() < 16 * 1024 {
        buf.resize(16 * 1024, 0); // 128 KB, 8-byte aligned
    }
    let mut out = Listing::default();
    let result = loop {
        // SAFETY: the buffer is writable for its whole length.
        let ok = unsafe {
            GetFileInformationByHandleEx(h, FileFullDirectoryInfo, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32)
        };
        if ok == 0 {
            // SAFETY: plain call.
            let err = unsafe { GetLastError() };
            break if err == ERROR_NO_MORE_FILES { Ok(()) } else { Err(std::io::Error::from_raw_os_error(err as i32)) };
        }
        let bytes = buf.len() * 8;
        let base = buf.as_ptr() as *const u8;
        let mut off = 0usize;
        loop {
            if off + std::mem::size_of::<FILE_FULL_DIR_INFO>() > bytes {
                break;
            }
            // SAFETY: the system wrote a FILE_FULL_DIR_INFO chain into the buffer; offsets stay inside it (checked).
            let info = unsafe { &*(base.add(off) as *const FILE_FULL_DIR_INFO) };
            let name_len = info.FileNameLength as usize / 2;
            let name_ptr = unsafe { base.add(off + std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName)) as *const u16 };
            if off + std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName) + name_len * 2 > bytes {
                break;
            }
            // SAFETY: bounds checked just above.
            let name = unsafe { std::slice::from_raw_parts(name_ptr, name_len) };
            let dots = name == [b'.' as u16] || name == [b'.' as u16, b'.' as u16];
            if !dots && name_len > 0 {
                let start = out.names.len() as u32;
                push_wtf8(&mut out.names, name);
                out.items.push(Item {
                    name_start: start,
                    name_len: out.names.len() as u32 - start,
                    meta: Meta {
                        size: info.EndOfFile.max(0) as u64,
                        mtime: info.LastWriteTime.max(0) as u64,
                        ctime: info.CreationTime.max(0) as u64,
                        attr: info.FileAttributes,
                    },
                    child: NONE,
                    // For a reparse point the EA size holds its tag (MS-FSCC, FileFullDirectoryInformation).
                    link: is_link(info.FileAttributes, info.EaSize),
                });
            }
            if info.NextEntryOffset == 0 {
                break;
            }
            off += info.NextEntryOffset as usize;
        }
    };
    // SAFETY: the caller opened it, for this.
    unsafe { CloseHandle(h) };
    result.map(|()| out)
}

/// An open folder's own dates and attributes.
fn own_meta(h: HANDLE) -> Option<Meta> {
    let mut i = FILE_BASIC_INFO::default();
    // SAFETY: a struct out-parameter of the stated size.
    let ok = unsafe { GetFileInformationByHandleEx(h, FileBasicInfo, (&mut i as *mut FILE_BASIC_INFO).cast(), std::mem::size_of::<FILE_BASIC_INFO>() as u32) };
    (ok != 0).then(|| Meta { size: 0, mtime: i.LastWriteTime.max(0) as u64, ctime: i.CreationTime.max(0) as u64, attr: i.FileAttributes })
}

/// A file or folder's own size, dates and attributes.
pub fn stat(path: &[u8]) -> Option<Meta> {
    details(path).ok()
}

/// Is there anything at this path? Also if this user may not look at it, which a drive's root folder can be.
pub fn exists(path: &[u8]) -> bool {
    details(path).map_or_else(|e| e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32), |_| true)
}

fn details(path: &[u8]) -> std::io::Result<Meta> {
    use windows_sys::Win32::Storage::FileSystem::{GetFileAttributesExW, GetFileExInfoStandard, WIN32_FILE_ATTRIBUTE_DATA};
    let wide = long_path(path);
    let mut d: WIN32_FILE_ATTRIBUTE_DATA = unsafe { std::mem::zeroed() };
    // SAFETY: NUL-terminated path, struct out-parameter.
    if unsafe { GetFileAttributesExW(wide.as_ptr(), GetFileExInfoStandard, (&mut d as *mut WIN32_FILE_ATTRIBUTE_DATA).cast()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let ft = |f: windows_sys::Win32::Foundation::FILETIME| (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64;
    Ok(Meta {
        size: (d.nFileSizeHigh as u64) << 32 | d.nFileSizeLow as u64,
        mtime: ft(d.ftLastWriteTime),
        ctime: ft(d.ftCreationTime),
        attr: d.dwFileAttributes,
    })
}

/// Is a reparse point with this tag a link to somewhere else (a name surrogate: junction, symbolic link), whose
/// target is indexed where it really is? Other reparse folders (OneDrive's cloud files, projected file systems)
/// hold their own files. An unknown tag (0) counts as a link.
pub fn is_link(attr: u32, tag: u32) -> bool {
    attr & ATTR_REPARSE != 0 && (tag == 0 || tag & 0x2000_0000 != 0)
}

/// `PoolPart.<guid>`: a DrivePool member's folder at a volume's root, whose files show through the pool instead.
pub fn is_pool_part(name: &[u8]) -> bool {
    name.len() > 9 && name[..9].eq_ignore_ascii_case(b"PoolPart.")
}

/// Is this item a folder the walk goes into (not a junction or link)?
pub fn descend(it: &Item) -> bool {
    it.meta.attr & ATTR_DIR != 0 && !it.link
}

/// A walked tree: listing 0 is the start folder; folders point at their listings through `Item::child`.
#[derive(Default)]
pub struct Tree {
    pub listings: Vec<Listing>,
    pub entries: u64,
    pub failed: u64,
    /// The start folder itself went away meanwhile (a drive, a network): this isn't all of it.
    pub cut: bool,
}

impl Tree {
    /// Nothing at all could be read: an offline share, a drive that went away, no access.
    pub fn unread(&self) -> bool {
        self.entries == 0 && self.failed > 0
    }
}

/// Joins several trees of the same folder (a pool's members) into one: folders with the same name (any case)
/// become one folder, and a file present on several members (DrivePool duplication) shows once, newest copy.
pub fn merge(trees: Vec<Tree>) -> Tree {
    let mut trees = trees.into_iter();
    let Some(mut out) = trees.next() else { return Tree::default() };
    for mut src in trees {
        out.failed += src.failed;
        out.cut |= src.cut;
        // (destination listing, source listing) pairs still to join.
        let mut todo = vec![(0u32, 0u32)];
        while let Some((dl, sl)) = todo.pop() {
            let s = std::mem::take(&mut src.listings[sl as usize]);
            let mut by_name: std::collections::HashMap<Vec<u8>, usize> = {
                let d = &out.listings[dl as usize];
                d.items.iter().enumerate().map(|(i, it)| (d.name(it).to_ascii_lowercase(), i)).collect()
            };
            for it in &s.items {
                let name = s.name(it);
                let key = name.to_ascii_lowercase();
                match by_name.get(&key) {
                    Some(&di) => {
                        let d = out.listings[dl as usize].items[di];
                        match (d.child != NONE, it.child != NONE) {
                            (true, true) => todo.push((d.child, it.child)),
                            (false, true) if d.meta.attr & ATTR_DIR != 0 => {
                                let c = adopt(&mut out, &mut src, it.child);
                                out.listings[dl as usize].items[di].child = c;
                            }
                            _ => {
                                let newer = (it.meta.mtime, it.meta.size) > (d.meta.mtime, d.meta.size);
                                if it.meta.attr & ATTR_DIR == 0 && newer {
                                    out.listings[dl as usize].items[di].meta = it.meta;
                                }
                            }
                        }
                    }
                    None => {
                        let child = if it.child != NONE { adopt(&mut out, &mut src, it.child) } else { NONE };
                        let d = &mut out.listings[dl as usize];
                        let start = d.names.len() as u32;
                        d.names.extend_from_slice(name);
                        by_name.insert(key, d.items.len());
                        d.items.push(Item { name_start: start, name_len: it.name_len, meta: it.meta, child, link: it.link });
                        out.entries += 1;
                    }
                }
            }
        }
    }
    out
}

/// Moves listing `sl` of `src`, with everything below it, into `dst`; returns its new id there.
fn adopt(dst: &mut Tree, src: &mut Tree, sl: u32) -> u32 {
    let top = dst.listings.len() as u32;
    dst.listings.push(Listing::default());
    let mut todo = vec![(top, sl)];
    while let Some((dl, sl)) = todo.pop() {
        let mut l = std::mem::take(&mut src.listings[sl as usize]);
        for it in &mut l.items {
            if it.child != NONE {
                let c = dst.listings.len() as u32;
                dst.listings.push(Listing::default());
                todo.push((c, it.child));
                it.child = c;
            }
        }
        dst.entries += l.items.len() as u64;
        dst.listings[dl as usize] = l;
    }
    top
}

/// Lists `root` and everything below it with `threads` threads, but for the folders `skip` names. `progress` counts
/// entries as they are read.
pub fn walk(root: &[u8], threads: usize, cancel: &AtomicBool, progress: &AtomicU64, skip: &(dyn Fn(&[u8]) -> bool + Sync)) -> Tree {
    struct Queue {
        jobs: Mutex<Vec<(u32, Vec<u8>)>>,
        ready: Condvar,
        pending: AtomicUsize,
    }
    let q = Queue { jobs: Mutex::new(vec![(0, root.to_vec())]), ready: Condvar::new(), pending: AtomicUsize::new(1) };
    let next_job = AtomicU32::new(1);
    let failed = AtomicU64::new(0);
    let cut = AtomicBool::new(false);
    let threads = threads.max(1);
    let results: Vec<Vec<(u32, Listing)>> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    crate::win::background_thread();
                    let mut mine = Vec::new();
                    let mut buf = Vec::new();
                    let (mut children, mut skipped) = (Vec::new(), Vec::new());
                    loop {
                        let job = {
                            let mut jobs = q.jobs.lock().unwrap_or_else(|p| p.into_inner());
                            loop {
                                if let Some(j) = jobs.pop() {
                                    break Some(j);
                                }
                                if q.pending.load(Ordering::Acquire) == 0 {
                                    break None;
                                }
                                jobs = q.ready.wait(jobs).unwrap_or_else(|p| p.into_inner());
                            }
                        };
                        let Some((id, path)) = job else { break };
                        let mut listing = if cancel.load(Ordering::Relaxed) || cut.load(Ordering::Relaxed) {
                            Listing::default()
                        } else {
                            list_dir(&path, &mut buf).unwrap_or_else(|e| {
                                failed.fetch_add(1, Ordering::Relaxed);
                                // This one folder, or all of it? (Then the rest needn't be tried: a network that is
                                // gone can take a minute to say so each time.)
                                if e.raw_os_error() != Some(ERROR_ACCESS_DENIED as i32) && !exists(root) {
                                    cut.store(true, Ordering::Relaxed);
                                }
                                Listing::default()
                            })
                        };
                        progress.fetch_add(listing.items.len() as u64, Ordering::Relaxed);
                        children.clear();
                        skipped.clear();
                        for i in 0..listing.items.len() {
                            let it = listing.items[i];
                            if !descend(&it) {
                                continue;
                            }
                            let mut child = Vec::with_capacity(path.len() + it.name_len as usize + 1);
                            child.extend_from_slice(&path);
                            if child.last() != Some(&b'\\') {
                                child.push(b'\\');
                            }
                            child.extend_from_slice(listing.name(&it));
                            if skip(&child) {
                                skipped.push(i);
                                continue;
                            }
                            let cid = next_job.fetch_add(1, Ordering::Relaxed);
                            listing.items[i].child = cid;
                            children.push((cid, child));
                        }
                        for &i in skipped.iter().rev() {
                            listing.items.remove(i);
                        }
                        mine.push((id, listing));
                        if !children.is_empty() {
                            q.pending.fetch_add(children.len(), Ordering::AcqRel);
                            let mut jobs = q.jobs.lock().unwrap_or_else(|p| p.into_inner());
                            jobs.append(&mut children);
                            q.ready.notify_all();
                        }
                        if q.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
                            let _g = q.jobs.lock().unwrap_or_else(|p| p.into_inner());
                            q.ready.notify_all();
                        }
                    }
                    mine
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });
    let count = next_job.load(Ordering::Relaxed) as usize;
    let mut listings: Vec<Listing> = (0..count).map(|_| Listing::default()).collect();
    let mut entries = 0;
    for part in results {
        for (id, l) in part {
            entries += l.items.len() as u64;
            listings[id as usize] = l;
        }
    }
    Tree { listings, entries, failed: failed.into_inner(), cut: cut.into_inner() }
}

/// Adds a walked tree below `parent` (in path order, each folder's entries by name) and returns how many
/// entries it added. Folder sizes are updated, the new folders' own and their ancestors'.
pub fn add_tree(idx: &mut Index, parent: u32, tree: &Tree) -> usize {
    let Some(first) = tree.listings.first() else { return 0 };
    let start = idx.len();
    let sorted = |l: &Listing| {
        let mut order: Vec<u32> = (0..l.items.len() as u32).collect();
        // Reversed, for the stack: the smallest name comes off first.
        order.sort_unstable_by(|&a, &b| cmp_name(l.name(&l.items[b as usize]), l.name(&l.items[a as usize])));
        order
    };
    // (listing, item, parent entry)
    let mut stack: Vec<(u32, u32, u32)> = sorted(first).into_iter().map(|i| (0, i, parent)).collect();
    while let Some((li, ii, p)) = stack.pop() {
        let l = &tree.listings[li as usize];
        let it = &l.items[ii as usize];
        let e = idx.push_raw(p, l.name(it), it.meta);
        if it.child != NONE {
            let cl = &tree.listings[it.child as usize];
            stack.extend(sorted(cl).into_iter().map(|i| (it.child, i, e)));
        }
    }
    // Folder sizes of the new part (children come after parents), then its total up the existing ancestors.
    let added = idx.len() - start;
    for e in (start..idx.len()).rev() {
        let p = idx.parent[e];
        if p != NONE && (p as usize) >= start {
            idx.set_size(p, idx.size(p) + idx.size(e as u32));
        }
    }
    let total: u64 = (start..idx.len()).filter(|&e| idx.parent[e] == parent).map(|e| idx.size(e as u32)).sum();
    idx.add_to_ancestors(parent, total as i64);
    // push_raw prepends, so each new folder's child list is in reverse name order; that's fine for lookups.
    added
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_a_real_folder() {
        let dir = std::env::temp_dir().join(format!("sf-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a").join("b")).unwrap();
        std::fs::write(dir.join("a").join("b").join("x.txt"), b"hello").unwrap();
        std::fs::write(dir.join("a").join("y.bin"), vec![0u8; 1000]).unwrap();
        std::fs::write(dir.join("Z \u{e9}t\u{e9}.txt"), b"").unwrap();
        let root = dir.to_string_lossy().into_owned();
        let cancel = AtomicBool::new(false);
        let progress = AtomicU64::new(0);
        let tree = walk(root.as_bytes(), 4, &cancel, &progress, &|_| false);
        assert_eq!(tree.entries, 5);
        assert_eq!(progress.load(Ordering::Relaxed), 5);
        let mut idx = Index::new();
        let r = idx.add_root(&root, Meta { attr: ATTR_DIR, ..Default::default() });
        add_tree(&mut idx, r, &tree);
        let paths: Vec<String> = (0..idx.len() as u32).map(|e| idx.path(e)).collect();
        assert_eq!(paths[1], format!("{root}\\a"));
        assert_eq!(paths[2], format!("{root}\\a\\b"));
        assert_eq!(paths[3], format!("{root}\\a\\b\\x.txt"));
        assert_eq!(paths[4], format!("{root}\\a\\y.bin"));
        assert_eq!(paths[5], format!("{root}\\Z \u{e9}t\u{e9}.txt"));
        assert_eq!(idx.size(r), 1005);
        assert_eq!(idx.size(1), 1005);
        assert_eq!(idx.size(2), 5);
        assert!(list_dir(format!("{root}\\missing").as_bytes(), &mut Vec::new()).is_err());
        let (listing, own) = list_folder(format!("{root}\\a").as_bytes(), &mut Vec::new()).unwrap();
        assert_eq!((listing.items.len(), own), (2, stat(format!("{root}\\a").as_bytes())));
        assert!(own.is_some_and(|m| m.attr & ATTR_DIR != 0 && m.mtime != 0 && m.ctime != 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A folder this user may not look at is there all the same. (A drive's root folder can be one: its files must not be
    /// taken for gone.)
    #[test]
    fn closed_folders_exist() {
        let dir = std::env::temp_dir().join(format!("sf-closed-{}", std::process::id()));
        let inside = dir.join("inside");
        std::fs::create_dir_all(&inside).unwrap();
        // (Everyone: neither its attributes nor, since they would tell as well, what is in the folder above.)
        let rights = |f: &std::path::Path, args: &[&str]| {
            assert!(std::process::Command::new("icacls").arg(f).args(args).output().unwrap().status.success(), "icacls {args:?}");
        };
        rights(&inside, &["/deny", "*S-1-1-0:(RA)"]);
        rights(&dir, &["/deny", "*S-1-1-0:(RD)"]);
        let path = |f: &std::path::Path| f.to_string_lossy().into_owned().into_bytes();
        let (seen, there) = (stat(&path(&inside)), exists(&path(&inside)));
        let gone = exists(&path(&dir.join("gone")));
        rights(&dir, &["/reset"]);
        rights(&inside, &["/reset"]);
        assert_eq!((seen, there, gone), (None, true, false));
        assert!(stat(&path(&inside)).is_some() && exists(&path(&inside)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn links_are_not_walked_into() {
        assert!(is_link(ATTR_DIR | ATTR_REPARSE, 0xA000_0003)); // junction
        assert!(is_link(ATTR_DIR | ATTR_REPARSE, 0xA000_000C)); // symbolic link
        assert!(is_link(ATTR_DIR | ATTR_REPARSE, 0)); // unknown
        assert!(!is_link(ATTR_DIR | ATTR_REPARSE, 0x9000_101A)); // OneDrive (cloud files)
        assert!(!is_link(ATTR_DIR, 0));
        // A real junction back to its own folder: listed, never walked into.
        let dir = std::env::temp_dir().join(format!("sf-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::write(dir.join("a").join("f.txt"), b"x").unwrap();
        let ok = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(dir.join("a").join("loop"))
            .arg(&dir)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "mklink /J");
        let tree = walk(dir.to_string_lossy().as_bytes(), 2, &AtomicBool::new(false), &AtomicU64::new(0), &|_| false);
        assert_eq!(tree.entries, 3); // a, a\f.txt, a\loop
        let a = list_dir(dir.join("a").to_string_lossy().as_bytes(), &mut Vec::new()).unwrap();
        let lp = a.items.iter().find(|it| a.name(it) == b"loop").unwrap();
        assert!(lp.link && !descend(lp));
        let _ = std::fs::remove_dir(dir.join("a").join("loop"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merges_pool_members() {
        let base = std::env::temp_dir().join(format!("sf-merge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (m1, m2) = (base.join("m1"), base.join("m2"));
        for m in [&m1, &m2] {
            std::fs::create_dir_all(m.join("Shared").join("Sub")).unwrap();
        }
        std::fs::write(m1.join("Shared").join("one.txt"), b"1").unwrap();
        std::fs::write(m2.join("Shared").join("two.txt"), b"22").unwrap();
        std::fs::write(m1.join("Shared").join("Sub").join("dup.bin"), b"old").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30)); // file times tick in milliseconds
        std::fs::write(m2.join("shared").join("sub").join("dup.bin"), b"newer").unwrap();
        std::fs::create_dir_all(m2.join("OnlyTwo").join("Deep")).unwrap();
        std::fs::write(m2.join("OnlyTwo").join("Deep").join("x"), b"").unwrap();
        let cancel = AtomicBool::new(false);
        let progress = AtomicU64::new(0);
        let trees: Vec<Tree> = [&m1, &m2]
            .iter()
            .map(|m| walk(m.to_string_lossy().as_bytes(), 2, &cancel, &progress, &|_| false))
            .collect();
        let merged = merge(trees);
        let mut idx = Index::new();
        let r = idx.add_root("P:", Meta { attr: ATTR_DIR, ..Default::default() });
        add_tree(&mut idx, r, &merged);
        let mut paths: Vec<String> = (0..idx.len() as u32).map(|e| idx.path(e)).collect();
        paths.sort();
        assert_eq!(
            paths,
            vec![
                "P:",
                "P:\\OnlyTwo",
                "P:\\OnlyTwo\\Deep",
                "P:\\OnlyTwo\\Deep\\x",
                "P:\\Shared",
                "P:\\Shared\\Sub",
                "P:\\Shared\\Sub\\dup.bin",
                "P:\\Shared\\one.txt",
                "P:\\Shared\\two.txt",
            ]
        );
        let dup = idx.lookup("P:\\Shared\\Sub\\dup.bin").unwrap();
        assert_eq!(idx.size(dup), 5, "the newest copy wins");
        assert_eq!(idx.size(r), 1 + 2 + 5);
        let _ = std::fs::remove_dir_all(&base);
    }
}
