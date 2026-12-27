//! Watching a volume's USN change journal, without administrator rights.
//!
//! `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL` works for any user on a handle to the volume's root folder, but its
//! records carry no names: only the changed file's ID, its folder's ID and why it changed. That is enough: each
//! record marks its folder as changed, the folder's path comes from `OpenFileById`, and the folder is listed
//! again (a folder this user may not open by the SearchForm service, if that is installed). The journal outlives the
//! program, so a start resumes where the index left off.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_DESCRIPTOR, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdType, FileNameInfo, GetFileInformationByHandleEx, OPEN_EXISTING,
    OpenFileById,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

use crate::win::wide;

const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00F4;
const FSCTL_READ_UNPRIVILEGED_USN_JOURNAL: u32 = 0x0009_03AB;
const ERROR_JOURNAL_NOT_ACTIVE: u32 = 1179;
const ERROR_JOURNAL_DELETE_IN_PROGRESS: u32 = 1178;
const ERROR_JOURNAL_ENTRY_DELETED: u32 = 1181;

const REASON_FILE_CREATE: u32 = 0x100;
const REASON_FILE_DELETE: u32 = 0x200;
const REASON_RENAME_OLD_NAME: u32 = 0x1000;
const REASON_RENAME_NEW_NAME: u32 = 0x2000;
const ATTR_DIRECTORY: u32 = 0x10;

#[derive(Debug)]
pub enum JournalError {
    /// No journal on this volume (or the file system has none).
    NotActive,
    /// The records since the requested position were overwritten, or the journal was recreated: rescan.
    Lost,
    Io(io::Error),
}

pub struct Journal {
    volume: String,
    /// The volume's root folder; not open between reads once nothing changes (see [`Journal::release`]).
    root: HANDLE,
    pub id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    paths: Paths,
    buf: Vec<u64>,
}

// SAFETY: the handle is used by one thread at a time (the watcher that owns the Journal).
unsafe impl Send for Journal {}

impl Drop for Journal {
    fn drop(&mut self) {
        self.release();
    }
}

/// What changed, by file ID: folders whose contents changed (a new folder is one of them), and folders renamed into
/// their name: one of the same name that the index has is another folder, with other things in it. A new folder isn't:
/// what comes into it is reported by itself, and DrivePool makes a folder the pool has long had whenever it puts the
/// first of its files on another disk.
#[derive(Default, Debug)]
pub struct Batch {
    pub dirty_folders: BTreeSet<u64>,
    /// With the folder each is in now (which is one of the others).
    pub fresh: BTreeMap<u64, u64>,
    /// How far the journal has been read.
    pub next_usn: i64,
}

/// Folders whose paths may not be true any more: those renamed or deleted themselves, and all that is below the ones that
/// something was renamed, or moved, out of.
#[derive(Default)]
struct Moved {
    folders: Vec<u64>,
    out_of: BTreeSet<u64>,
}

/// Where folders are on their volume, by file ID (None: it is gone), so that Windows isn't asked at every change.
#[derive(Default)]
struct Paths(HashMap<u64, Option<String>>);

impl Paths {
    /// Drops the paths that may not be true any more after these records. (Everything below the old parent of a renamed
    /// folder: what was called what isn't known, the journal has no names here.) `find` asks Windows where a folder is.
    ///
    /// A path from now can be later than the rename: then one of the folders above was renamed since, and that rename is
    /// in the journal too, further on. It drops what this one misses, so once everything in the journal has been read
    /// (and only then are paths asked for) none is left that is out of date.
    fn drop_moved(&mut self, moved: &Moved, mut find: impl FnMut(u64) -> Option<String>) {
        if self.0.is_empty() {
            return;
        }
        let mut tops = HashSet::new();
        for id in &moved.out_of {
            match self.0.get(id).cloned().flatten().or_else(|| find(*id)) {
                Some(p) => tops.insert(p.trim_end_matches('\\').to_string()),
                None => return self.0.clear(),
            };
        }
        if !tops.is_empty() {
            let below = |p: &String| p.match_indices('\\').any(|(i, _)| tops.contains(&p[..i]));
            self.0.retain(|_, p| !p.as_ref().is_some_and(below));
        }
        // (Last: until then these paths say where the others were.)
        moved.folders.iter().for_each(|id| _ = self.0.remove(id));
    }
}

fn open_root(volume: &str) -> io::Result<HANDLE> {
    // SAFETY: a NUL-terminated path; the caller closes the handle.
    let h = unsafe {
        CreateFileW(
            wide(volume).as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE { Err(io::Error::last_os_error()) } else { Ok(h) }
}

impl Journal {
    /// Opens `volume` (`\\?\Volume{guid}\` or `C:\`).
    pub fn open(volume: &str) -> Result<Journal, JournalError> {
        let root = open_root(volume).map_err(JournalError::Io)?;
        let mut j = Journal { volume: volume.to_string(), root, id: 0, first_usn: 0, next_usn: 0, paths: Paths::default(), buf: Vec::new() };
        j.query()?;
        Ok(j)
    }

    /// Closes the volume until the next read: an open handle keeps Windows from ejecting a USB disk.
    pub fn release(&mut self) {
        if self.root != INVALID_HANDLE_VALUE {
            // SAFETY: opened by `open_root`.
            unsafe { CloseHandle(self.root) };
            self.root = INVALID_HANDLE_VALUE;
        }
    }

    fn handle(&mut self) -> io::Result<HANDLE> {
        if self.root == INVALID_HANDLE_VALUE {
            self.root = open_root(&self.volume)?;
        }
        Ok(self.root)
    }

    fn query(&mut self) -> Result<(), JournalError> {
        let mut out = [0u64; 8];
        let mut got = 0u32;
        // SAFETY: output buffer of the stated size.
        let ok = unsafe {
            DeviceIoControl(
                self.root,
                FSCTL_QUERY_USN_JOURNAL,
                std::ptr::null(),
                0,
                out.as_mut_ptr().cast(),
                64,
                &mut got,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            // SAFETY: plain call.
            return Err(match unsafe { GetLastError() } {
                ERROR_JOURNAL_NOT_ACTIVE | ERROR_JOURNAL_DELETE_IN_PROGRESS | 1 => JournalError::NotActive,
                e => JournalError::Io(io::Error::from_raw_os_error(e as i32)),
            });
        }
        self.id = out[0];
        self.first_usn = out[1] as i64;
        self.next_usn = out[2] as i64;
        Ok(())
    }

    /// Adds the records from `b.next_usn` on, at most one buffer's worth, and moves that on. Fails with `Lost` if the
    /// journal doesn't keep them any more.
    fn read(&mut self, journal_id: u64, b: &mut Batch) -> Result<(), JournalError> {
        if journal_id != self.id {
            return Err(JournalError::Lost);
        }
        // READ_USN_JOURNAL_DATA_V0: StartUsn, ReasonMask, ReturnOnlyOnClose, Timeout, BytesToWaitFor, UsnJournalID
        let mut input = [0u8; 40];
        input[0..8].copy_from_slice(&b.next_usn.to_le_bytes());
        input[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        input[32..40].copy_from_slice(&journal_id.to_le_bytes());
        let h = self.handle().map_err(JournalError::Io)?;
        let mut buf = std::mem::take(&mut self.buf);
        buf.resize(64 * 1024 / 8, 0);
        let mut got = 0u32;
        // SAFETY: input and output buffers of the stated sizes.
        let ok = unsafe {
            DeviceIoControl(
                h,
                FSCTL_READ_UNPRIVILEGED_USN_JOURNAL,
                input.as_ptr().cast(),
                input.len() as u32,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                &mut got,
                std::ptr::null_mut(),
            )
        };
        // SAFETY: plain call.
        let error = unsafe { GetLastError() };
        if ok != 0 {
            // SAFETY: the buffer is u64-backed; reinterpreting it as bytes for parsing.
            let moved = parse(unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, got as usize) }, b);
            let mut paths = std::mem::take(&mut self.paths);
            paths.drop_moved(&moved, |id| self.find(id).ok());
            self.paths = paths;
        }
        self.buf = buf;
        match error {
            _ if ok != 0 => Ok(()),
            ERROR_JOURNAL_ENTRY_DELETED | ERROR_JOURNAL_DELETE_IN_PROGRESS => Err(JournalError::Lost),
            ERROR_JOURNAL_NOT_ACTIVE => Err(JournalError::NotActive),
            e => Err(JournalError::Io(io::Error::from_raw_os_error(e as i32))),
        }
    }

    /// Asks Windows for the path of the folder with this ID, or the service if this user may not open it.
    fn find(&mut self, frn: u64) -> io::Result<String> {
        self.handle().and_then(|root| path_by_id(root, frn)).or_else(|e| match e.raw_os_error() {
            Some(x) if x == ERROR_ACCESS_DENIED as i32 => super::mft::path_via_service(&self.volume, frn),
            _ => Err(e),
        })
    }
}

/// Adds the records in `bytes`, as Windows gives them, to `b`.
fn parse(bytes: &[u8], b: &mut Batch) -> Moved {
    let mut moved = Moved::default();
    if bytes.len() < 8 {
        return moved;
    }
    b.next_usn = i64::from_le_bytes(bytes[0..8].try_into().unwrap());
    let mut off = 8;
    while off + 60 <= bytes.len() {
        let len = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
        if len < 60 || off + len > bytes.len() {
            break;
        }
        let r = &bytes[off..off + len];
        let major = u16::from_le_bytes([r[4], r[5]]);
        if major == 2 {
            let frn = u64::from_le_bytes(r[8..16].try_into().unwrap());
            let parent = u64::from_le_bytes(r[16..24].try_into().unwrap());
            let reason = u32::from_le_bytes(r[40..44].try_into().unwrap());
            let attrs = u32::from_le_bytes(r[52..56].try_into().unwrap());
            if attrs & ATTR_DIRECTORY != 0 {
                if reason & REASON_RENAME_OLD_NAME != 0 {
                    moved.out_of.insert(parent);
                }
                if reason & (REASON_RENAME_OLD_NAME | REASON_RENAME_NEW_NAME | REASON_FILE_DELETE) != 0 {
                    moved.folders.push(frn);
                }
                if reason & REASON_RENAME_NEW_NAME != 0 {
                    b.fresh.insert(frn, parent);
                } else if reason & REASON_FILE_CREATE != 0 {
                    b.dirty_folders.insert(frn);
                }
            }
            b.dirty_folders.insert(parent);
        }
        off += len;
    }
    moved
}

/// What following a journal takes: [`Journal`], or in tests one whose drive goes away in the middle.
pub trait Records {
    /// Adds everything from `b.next_usn` on, up to now.
    fn read_all(&mut self, b: &mut Batch) -> Result<(), JournalError>;
    /// The path (from the volume's root, `\Users\x`) of the folder with this ID, or None if it is gone.
    fn folder_path(&mut self, frn: u64) -> Option<String>;
    /// Has the volume been there since it was opened for the last read? (Once it goes, what is open on it stays dead,
    /// also when it is back at once.)
    fn there(&mut self) -> bool;
}

impl Records for Journal {
    fn read_all(&mut self, b: &mut Batch) -> Result<(), JournalError> {
        loop {
            let before = b.next_usn;
            self.read(self.id, b)?;
            if b.next_usn == before {
                return Ok(());
            }
        }
    }

    fn folder_path(&mut self, frn: u64) -> Option<String> {
        if let Some(p) = self.paths.0.get(&frn) {
            return p.clone();
        }
        let found = self.find(frn);
        // (One that can't be asked for now, or not by this user, can be another time.)
        let gone = found.as_ref().is_err_and(|e| e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32));
        let path = found.ok();
        if path.is_some() || gone {
            if self.paths.0.len() >= MOST_PATHS {
                self.paths.0.clear();
            }
            self.paths.0.insert(frn, path.clone());
        }
        path
    }

    fn there(&mut self) -> bool {
        let id = self.id;
        self.root != INVALID_HANDLE_VALUE && self.query().is_ok() && self.id == id
    }
}

/// About a megabyte.
const MOST_PATHS: usize = 10_000;

/// Folders with changes, folders renamed into their name (each with the folder it is in now: only listing that one tells
/// that it is another), and with the last of them the stretch of the journal that this was all of.
pub type Report<'a> = dyn FnMut(Vec<String>, Vec<String>, Option<(i64, i64)>) + 'a;

/// Reports what changed on a volume from `done` on, up to now, and moves that on. All there is to read is read before any
/// folder's path is asked for, which can take long at the lowest disk priority: the journal keeps only so much, and a
/// burst writes that in seconds. With many paths to ask for, it is read again after every `turn`, and what was found is
/// reported. `done` never moves past anything that hasn't been; on an error, or once `over`, the rest comes next time.
pub fn follow(r: &mut impl Records, done: &mut i64, turn: Duration, over: &dyn Fn() -> bool, report: &mut Report) -> Result<(), JournalError> {
    let mut next = Batch { next_usn: *done, ..Default::default() };
    r.read_all(&mut next)?;
    while next.next_usn != *done {
        let to = next.next_usn;
        let now = std::mem::replace(&mut next, Batch { next_usn: to, ..Default::default() });
        let (mut folders, mut fresh, mut since) = (Vec::new(), Vec::new(), Instant::now());
        let renamed = now.fresh.iter().map(|(&id, &parent)| (parent, Some(id)));
        for (folder, renamed) in renamed.chain(now.dirty_folders.iter().map(|&id| (id, None))) {
            if over() {
                return Ok(());
            }
            folders.extend(r.folder_path(folder));
            fresh.extend(renamed.and_then(|id| r.folder_path(id)));
            if since.elapsed() >= turn {
                r.read_all(&mut next)?;
                report(std::mem::take(&mut folders), std::mem::take(&mut fresh), None);
                since = Instant::now();
            }
        }
        if !r.there() {
            // Folders that weren't found needn't be gone.
            return Err(JournalError::Io(io::ErrorKind::NotConnected.into()));
        }
        report(folders, fresh, Some((*done, to)));
        *done = to;
    }
    Ok(())
}

/// The path (from the volume's root) of the file or folder with this ID on the volume of `root`.
fn path_by_id(root: HANDLE, frn: u64) -> io::Result<String> {
    let mut id: FILE_ID_DESCRIPTOR = unsafe { std::mem::zeroed() };
    id.dwSize = std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32;
    id.Type = FileIdType;
    id.Anonymous.FileId = frn as i64;
    // SAFETY: a valid descriptor; hardly any access rights are needed to read the name.
    let h = unsafe {
        OpenFileById(
            root,
            &id,
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u32; 8 * 1024];
    // SAFETY: FILE_NAME_INFO is a length followed by UTF-16; the buffer is large enough for any path.
    let ok = unsafe { GetFileInformationByHandleEx(h, FileNameInfo, buf.as_mut_ptr().cast(), (buf.len() * 4) as u32) };
    let failed = io::Error::last_os_error();
    // SAFETY: opened above.
    unsafe { CloseHandle(h) };
    if ok == 0 {
        return Err(failed);
    }
    let len = buf[0] as usize / 2;
    // SAFETY: the name follows the 4-byte length, inside the buffer.
    let w = unsafe { std::slice::from_raw_parts((buf.as_ptr() as *const u16).add(2), len.min(buf.len() * 2 - 2)) };
    Ok(String::from_utf16_lossy(w))
}

/// For the service: [`path_by_id`] on the volume `C:` or `\\?\Volume{guid}\`.
pub fn path_on_volume(volume: &str, frn: u64) -> io::Result<String> {
    let root = open_root(&format!("{}\\", volume.trim_end_matches('\\')))?;
    let path = path_by_id(root, frn);
    // SAFETY: opened above.
    unsafe { CloseHandle(root) };
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file made in a temp folder shows up in C:'s journal as a change to that folder.
    #[test]
    fn sees_a_new_file() {
        let dir = std::env::temp_dir().join(format!("sf-journal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The long path on its own volume (a TEMP like C:\Users\RUNNER~1\... is an 8.3 name; the journal gives long ones).
        let want = std::fs::canonicalize(&dir).unwrap().to_string_lossy().to_ascii_lowercase();
        let drive = want.trim_start_matches(r"\\?\").get(..2).unwrap_or("c:").to_string();
        let mut j = match Journal::open(&format!("{drive}\\")) {
            Ok(j) => j,
            Err(e) => {
                eprintln!("no journal on {drive} ({e:?}): skipped");
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
        };
        let start = j.next_usn;
        std::fs::write(dir.join("hello.txt"), b"x").unwrap();
        // The folders reported from `from` on, and the renamed ones, as paths below this test's own: other programs change
        // and rename theirs on the same drive meanwhile. Released after (as between looks).
        let own = want.trim_start_matches(r"\\?\")[2..].to_string();
        let seen = |j: &mut Journal, from: i64| {
            let (mut to, mut dirty, mut fresh) = (from, Vec::new(), Vec::new());
            let one = |p: &String| p.to_ascii_lowercase().strip_prefix(&own).filter(|p| p.is_empty() || p.starts_with('\\')).map(String::from);
            let below = |paths: Vec<String>| paths.iter().filter_map(one).collect::<Vec<_>>();
            follow(j, &mut to, Duration::from_secs(60), &|| false, &mut |folders, renamed, _| {
                dirty.extend(below(folders));
                fresh.extend(below(renamed));
            })
            .unwrap();
            j.release();
            (to, dirty, fresh)
        };
        let (from, dirty, _) = seen(&mut j, start);
        assert!(dirty.contains(&String::new()), "the temp folder's change was not seen");
        // A folder renamed while only a folder below it is known by path: later changes there have the new path.
        std::fs::create_dir_all(dir.join("app").join("src")).unwrap();
        let (from, dirty, fresh) = seen(&mut j, from);
        assert!(dirty.iter().any(|p| p == "\\app\\src"), "new folders are reported: {dirty:?}");
        assert!(fresh.is_empty(), "but not as others in the place of old ones: {fresh:?}");
        std::fs::write(dir.join("app").join("src").join("a.rs"), b"x").unwrap();
        let (from, dirty, _) = seen(&mut j, from);
        assert!(dirty.iter().any(|p| p == "\\app\\src"), "{dirty:?}");
        std::fs::rename(dir.join("app"), dir.join("app2")).unwrap();
        std::fs::write(dir.join("app2").join("src").join("b.rs"), b"x").unwrap();
        let (from, dirty, fresh) = seen(&mut j, from);
        assert!(dirty.iter().any(|p| p == "\\app2\\src"), "the new path is found: {dirty:?}");
        assert!(!dirty.iter().any(|p| p == "\\app\\src"), "{dirty:?}");
        assert_eq!(fresh, ["\\app2"]);
        // A hard link made in another folder: that folder has a new name in it.
        std::fs::create_dir_all(dir.join("links")).unwrap();
        let (from, _, _) = seen(&mut j, from);
        std::fs::hard_link(dir.join("app2").join("src").join("b.rs"), dir.join("links").join("b.rs")).unwrap();
        let (from, dirty, _) = seen(&mut j, from);
        assert!(dirty.iter().any(|p| p == "\\links"), "the link's folder is reported: {dirty:?}");
        // A folder that is gone is gone for good; its path isn't asked for again.
        let id = {
            use std::os::windows::fs::OpenOptionsExt;
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
            let folder = std::fs::OpenOptions::new().access_mode(0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(dir.join("app2").join("src")).unwrap();
            let mut i = BY_HANDLE_FILE_INFORMATION::default();
            // SAFETY: an open handle and a struct out-parameter.
            assert!(unsafe { GetFileInformationByHandle(folder.as_raw_handle(), &mut i) } != 0);
            (i.nFileIndexHigh as u64) << 32 | i.nFileIndexLow as u64
        };
        assert!(j.folder_path(id).is_some_and(|p| p.to_ascii_lowercase().ends_with("\\app2\\src")));
        let _ = std::fs::remove_dir_all(&dir);
        let (from, _, _) = seen(&mut j, from);
        assert_eq!((j.folder_path(id), j.paths.0.get(&id)), (None, Some(&None)));
        j.release();
        assert!(!j.there(), "closed: nothing says so");
        let mut b = Batch { next_usn: from, ..Default::default() };
        assert!(j.read_all(&mut b).is_ok() && j.there());
        // The end of what was read is a place in the journal as Windows gives it: a start must not take it for lost.
        assert!((j.first_usn..=j.next_usn).contains(&b.next_usn), "{} in {}..={}", b.next_usn, j.first_usn, j.next_usn);
        assert!(matches!(j.read(j.id ^ 1, &mut b), Err(JournalError::Lost)));
    }

    /// A record as Windows writes it (of a folder).
    fn record(id: u64, parent: u64, reason: u32) -> Vec<u8> {
        let mut r = vec![0u8; 64];
        for (at, bytes) in [(0, &64u32.to_le_bytes()[..]), (4, &2u16.to_le_bytes()), (8, &id.to_le_bytes()), (16, &parent.to_le_bytes()), (40, &reason.to_le_bytes()), (52, &ATTR_DIRECTORY.to_le_bytes())] {
            r[at..at + bytes.len()].copy_from_slice(bytes);
        }
        r
    }

    /// Folders of a volume: where each is and what it is called; and the journal of what happened to them.
    struct Volume {
        at: HashMap<u64, (u64, u32)>,
        log: Vec<Vec<u8>>,
        rng: u64,
        made: u64,
    }

    const TOP: u64 = 5;

    impl Volume {
        fn below(&mut self, n: usize) -> usize {
            self.rng ^= self.rng >> 12;
            self.rng ^= self.rng << 25;
            self.rng ^= self.rng >> 27;
            (self.rng.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n.max(1)
        }

        fn any(&mut self) -> u64 {
            let mut ids: Vec<u64> = self.at.keys().copied().collect();
            ids.sort_unstable();
            ids.push(TOP);
            ids[self.below(ids.len())]
        }

        fn path(&self, id: u64) -> Option<String> {
            if id == TOP {
                return Some("\\".into());
            }
            let (parent, name) = self.at.get(&id)?;
            Some(format!("{}\\{name}", self.path(*parent)?.trim_end_matches('\\')))
        }

        fn make(&mut self, id: u64, parent: u64, name: u32) {
            self.at.insert(id, (parent, name));
            self.log.push(record(id, parent, REASON_FILE_CREATE));
        }

        fn rename(&mut self, id: u64, parent: u64, name: u32) {
            let (from, _) = self.at.insert(id, (parent, name)).unwrap();
            self.log.push(record(id, from, REASON_RENAME_OLD_NAME));
            self.log.push(record(id, parent, REASON_RENAME_NEW_NAME));
        }

        fn delete(&mut self, id: u64) {
            let (parent, _) = self.at.remove(&id).unwrap();
            self.log.push(record(id, parent, REASON_FILE_DELETE));
        }

        /// A folder made, renamed, moved, or deleted once what is in it was moved away.
        fn something(&mut self) {
            let (id, to, name) = (self.any(), self.any(), self.below(4) as u32);
            let inside = std::iter::successors(Some(to), |p| self.at.get(p).map(|a| a.0)).any(|p| p == id);
            let kind = self.below(8);
            if id == TOP || kind < 2 {
                self.made += 1;
                self.make(self.made, to, name);
            } else if kind < 5 {
                self.rename(id, self.at[&id].0, name);
            } else if !inside {
                if kind < 7 {
                    return self.rename(id, to, name);
                }
                let mut within: Vec<(u64, u32)> = self.at.iter().filter(|(_, a)| a.0 == id).map(|(c, a)| (*c, a.1)).collect();
                within.sort_unstable();
                within.into_iter().for_each(|(c, name)| self.rename(c, to, name));
                self.delete(id);
            }
        }

        /// The records from `from` on, at most so many, as one read gives them.
        fn read(&self, from: usize, most: usize) -> Vec<u8> {
            [0u8; 8].into_iter().chain(self.log[from..].iter().take(most).flatten().copied()).collect()
        }
    }

    fn volume(rng: u64) -> Volume {
        Volume { at: HashMap::new(), log: Vec::new(), rng, made: 100 }
    }

    /// Folders in each other renamed, their records read at once or one after the other.
    #[test]
    fn nested_folders_renamed() {
        // \1\2\3 and \4\5, of which these are kept; then what happens to them.
        type Happens = fn(&mut Volume);
        let cases: [(&str, &[u64], Happens); 6] = [
            ("the inner one, then the outer one", &[11, 12, 13], |v| (v.rename(12, 11, 7), v.rename(11, TOP, 8)).1),
            ("the outer one, then the inner one", &[13], |v| (v.rename(11, TOP, 8), v.rename(12, 11, 7)).1),
            ("one that is moved, and then what it was in", &[13], |v| (v.rename(12, 14, 7), v.rename(11, TOP, 8)).1),
            ("one that is moved out of a folder which is then deleted", &[13], |v| (v.rename(12, 14, 2), v.delete(11)).1),
            ("there and back", &[12, 13], |v| (v.rename(11, TOP, 8), v.rename(12, 11, 7), v.rename(12, 11, 2), v.rename(11, TOP, 1)).3),
            ("one another takes the name of", &[11, 12, 13], |v| (v.rename(11, TOP, 8), v.rename(14, TOP, 1)).1),
        ];
        for (what, kept, happens) in cases {
            for at_once in [1, 2, 100] {
                let mut v = volume(1);
                for (id, parent, name) in [(11, TOP, 1), (12, 11, 2), (13, 12, 3), (14, TOP, 4), (15, 14, 5)] {
                    v.make(id, parent, name);
                }
                let (mut paths, mut read) = (Paths::default(), v.log.len());
                for id in kept {
                    paths.0.insert(*id, v.path(*id));
                }
                happens(&mut v);
                while read < v.log.len() {
                    paths.drop_moved(&parse(&v.read(read, at_once), &mut Batch::default()), |id| v.path(id));
                    read += at_once;
                }
                for (id, p) in &paths.0 {
                    assert_eq!(*p, v.path(*id), "{what}, {at_once} at once: folder {id}");
                }
            }
        }
        // What has nothing to do with it stays.
        let mut v = volume(1);
        for (id, parent, name) in [(11, TOP, 1), (12, 11, 2), (13, 12, 3), (14, 11, 4), (15, 14, 5)] {
            v.make(id, parent, name);
        }
        let mut paths = Paths((11..=15).map(|id| (id, v.path(id))).collect());
        let read = v.log.len();
        v.rename(13, 12, 9);
        paths.drop_moved(&parse(&v.read(read, 100), &mut Batch::default()), |id| v.path(id));
        assert_eq!(paths.0.keys().copied().collect::<BTreeSet<_>>(), BTreeSet::from([11, 12, 14, 15]));
    }

    /// Folders renamed, moved into each other and deleted at random, also while the journal is being read and while paths
    /// are asked for meanwhile: once all of it has been read, every path that is kept is true, and a good part is kept.
    #[test]
    fn kept_paths_are_true() {
        let (mut kept, mut had) = (0, 0);
        for seed in 1..=150u64 {
            let v = std::cell::RefCell::new(volume(seed * 0x9E37_79B9));
            let (mut paths, mut read) = (Paths::default(), 0);
            for _ in 0..60 {
                let n = v.borrow_mut().below(8);
                (0..n).for_each(|_| v.borrow_mut().something());
                had += paths.0.len();
                // Read all there is, some records at a time, while more is happening.
                loop {
                    let mut busy = v.borrow_mut();
                    if read == busy.log.len() {
                        break;
                    }
                    let most = 1 + busy.below(5);
                    let bytes = busy.read(read, most);
                    read = (read + most).min(busy.log.len());
                    drop(busy);
                    let moved = parse(&bytes, &mut Batch::default());
                    paths.drop_moved(&moved, |id| {
                        let mut v = v.borrow_mut();
                        if v.below(3) == 0 {
                            v.something();
                        }
                        v.path(id)
                    });
                    if v.borrow_mut().below(4) == 0 {
                        v.borrow_mut().something();
                    }
                }
                kept += paths.0.len();
                for (id, p) in &paths.0 {
                    assert_eq!(*p, v.borrow().path(*id), "seed {seed}, folder {id}");
                }
                for _ in 0..3 {
                    let id = v.borrow_mut().any();
                    let p = v.borrow().path(id);
                    paths.0.insert(id, p);
                }
            }
        }
        assert!(kept * 3 > had, "{kept} of {had}");
    }

    /// A journal in which these folders change one after the other, as far as it is `written`.
    struct Script {
        written: i64,
        goes: Option<usize>,
        asked: usize,
        /// Something is written while paths are asked for.
        busy: i64,
        lost: bool,
    }

    impl Records for Script {
        fn read_all(&mut self, b: &mut Batch) -> Result<(), JournalError> {
            if self.lost {
                return Err(JournalError::Lost);
            }
            b.dirty_folders.extend((b.next_usn..self.written).map(|i| i as u64));
            if (b.next_usn..self.written).contains(&3) {
                b.fresh.insert(1000, 3); // folder 3 has a renamed one in it
            }
            b.next_usn = self.written;
            Ok(())
        }

        fn folder_path(&mut self, id: u64) -> Option<String> {
            self.asked += 1;
            if self.busy > 0 {
                (self.written, self.busy) = (self.written + 1, self.busy - 1);
            }
            self.there().then(|| format!(r"\{id}"))
        }

        fn there(&mut self) -> bool {
            self.goes.is_none_or(|n| self.asked < n)
        }
    }

    #[test]
    fn a_position_follows_what_was_reported() {
        type Reports = Vec<(Vec<String>, Vec<String>, Option<(i64, i64)>)>;
        let run = |s: &mut Script, done: &mut i64, turn: u64, over: &dyn Fn() -> bool| {
            let mut out: Reports = Vec::new();
            let r = follow(s, done, Duration::from_secs(turn), over, &mut |d, f, read| out.push((d, f, read)));
            (r.map_err(|e| matches!(e, JournalError::Lost)), out)
        };
        let script = |written| Script { written, goes: None, asked: 0, busy: 0, lost: false };
        let names = |ids: std::ops::Range<i64>| ids.map(|i| format!(r"\{i}")).collect::<BTreeSet<_>>();
        // Nothing new; then all at once, the renamed folder together with the one it is in.
        let (mut s, mut done) = (script(0), 0);
        assert_eq!(run(&mut s, &mut done, 9, &|| false), (Ok(()), vec![]));
        s.written = 5;
        let (r, out) = run(&mut s, &mut done, 9, &|| false);
        assert!(r.is_ok() && done == 5 && out.len() == 1);
        assert_eq!((out[0].0.iter().cloned().collect::<BTreeSet<_>>(), &out[0].1, out[0].2), (names(0..5), &vec![r"\1000".to_string()], Some((0, 5))));
        // More comes while paths are asked for (a turn is over after each one): the journal is read in between, everything
        // is reported, and each position comes after what was before it.
        let (mut s, mut done) = (Script { busy: 20, ..script(5) }, 0);
        let (r, out) = run(&mut s, &mut done, 0, &|| false);
        assert!(r.is_ok() && done == 25 && s.written == 25);
        let (mut seen, mut at) = (BTreeSet::new(), 0);
        for (folders, fresh, read) in &out {
            seen.extend(folders.iter().cloned());
            assert!(fresh.is_empty() || folders.contains(&r"\3".to_string()), "a renamed folder without the one it is in");
            if let Some((from, to)) = read {
                assert!(*from == at && names(0..*to).is_subset(&seen), "{read:?} without {:?}", names(0..*to).difference(&seen));
                at = *to;
            }
        }
        assert_eq!((at, out.iter().filter(|o| !o.1.is_empty()).count()), (25, 1));
        // The drive goes away while paths are asked for: no position, and the next time it all comes again.
        let (mut s, mut done) = (Script { goes: Some(2), ..script(5) }, 0);
        let (r, out) = run(&mut s, &mut done, 9, &|| false);
        assert_eq!((r, out, done), (Err(false), vec![], 0));
        s.goes = None;
        assert_eq!(run(&mut s, &mut done, 9, &|| false).1[0].2, Some((0, 5)));
        // The journal lost records, or this was called off.
        let (mut s, mut done) = (Script { lost: true, ..script(5) }, 0);
        assert_eq!((run(&mut s, &mut done, 9, &|| false).0, done), (Err(true), 0));
        s.lost = false;
        assert_eq!((run(&mut s, &mut done, 9, &|| true), done), ((Ok(()), vec![]), 0));
    }
}
