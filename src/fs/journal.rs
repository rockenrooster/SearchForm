//! Watching a volume's USN change journal, without administrator rights.
//!
//! `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL` works for any user on a handle to the volume's root folder, but its
//! records carry no names: only the changed file's ID, its folder's ID and why it changed. That is enough: each
//! record marks its folder as changed, the folder's path comes from `OpenFileById`, and the folder is listed
//! again (a folder this user may not open by the SearchForm service, if that is installed). The journal outlives the
//! program, so a start resumes where the index left off.

use std::collections::HashMap;
use std::io;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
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
    names: HashMap<u64, Option<String>>,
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
    pub dirty_folders: Vec<u64>,
    pub fresh: Vec<u64>,
    pub next_usn: i64,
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
        let mut j = Journal { volume: volume.to_string(), root, id: 0, first_usn: 0, next_usn: 0, names: HashMap::new() };
        j.query()?;
        Ok(j)
    }

    /// Has the volume been there since it was opened for the last read? (Once it goes, what is open on it stays dead,
    /// also when it is back at once.)
    pub fn there(&mut self) -> bool {
        let id = self.id;
        self.root != INVALID_HANDLE_VALUE && self.query().is_ok() && self.id == id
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

    /// Records from `from` on (at most one buffer's worth; call again with the returned `next_usn` until it
    /// stops moving). Fails with `Lost` if `from` is older than the journal keeps.
    pub fn read(&mut self, journal_id: u64, from: i64) -> Result<Batch, JournalError> {
        if journal_id != self.id {
            return Err(JournalError::Lost);
        }
        // READ_USN_JOURNAL_DATA_V0: StartUsn, ReasonMask, ReturnOnlyOnClose, Timeout, BytesToWaitFor, UsnJournalID
        let mut input = [0u8; 40];
        input[0..8].copy_from_slice(&from.to_le_bytes());
        input[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        input[32..40].copy_from_slice(&journal_id.to_le_bytes());
        let mut buf = vec![0u64; 64 * 1024 / 8];
        let mut got = 0u32;
        let h = self.handle().map_err(JournalError::Io)?;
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
        if ok == 0 {
            // SAFETY: plain call.
            return Err(match unsafe { GetLastError() } {
                ERROR_JOURNAL_ENTRY_DELETED | ERROR_JOURNAL_DELETE_IN_PROGRESS => JournalError::Lost,
                ERROR_JOURNAL_NOT_ACTIVE => JournalError::NotActive,
                e => JournalError::Io(io::Error::from_raw_os_error(e as i32)),
            });
        }
        // SAFETY: the buffer is u64-backed; reinterpreting it as bytes for parsing.
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, got as usize) };
        Ok(self.parse(bytes, from))
    }

    fn parse(&mut self, bytes: &[u8], from: i64) -> Batch {
        let mut b = Batch { next_usn: from, ..Default::default() };
        if bytes.len() < 8 {
            return b;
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
                    // A renamed or moved folder: the path of everything below it changed, and which cached
                    // folders are below it isn't known. A deleted one takes only its own path with it.
                    if reason & REASON_RENAME_OLD_NAME != 0 {
                        self.names.clear();
                    } else if reason & REASON_FILE_DELETE != 0 {
                        self.names.remove(&frn);
                    }
                    if reason & REASON_RENAME_NEW_NAME != 0 {
                        b.fresh.push(frn);
                    } else if reason & REASON_FILE_CREATE != 0 {
                        b.dirty_folders.push(frn);
                    }
                }
                b.dirty_folders.push(parent);
            }
            off += len;
        }
        for v in [&mut b.dirty_folders, &mut b.fresh] {
            v.sort_unstable();
            v.dedup();
        }
        b
    }

    /// The path (from the volume's root, `\Users\x`) of the folder with this ID, or None if it is gone.
    pub fn folder_path(&mut self, frn: u64) -> Option<String> {
        if let Some(p) = self.names.get(&frn) {
            return p.clone();
        }
        let p = self.handle().and_then(|root| path_by_id(root, frn)).or_else(|e| match e.raw_os_error() {
            Some(x) if x == ERROR_ACCESS_DENIED as i32 => super::mft::path_via_service(&self.volume, frn),
            _ => Err(e),
        });
        let p = p.ok();
        if self.names.len() > 100_000 {
            self.names.clear();
        }
        self.names.insert(frn, p.clone());
        p
    }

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
        // The folders reported from `from` on, and the new ones, each released after (as between polls).
        let seen = |j: &mut Journal, from: i64| {
            let (mut from, mut dirty, mut fresh) = (from, Vec::new(), Vec::new());
            loop {
                let b = j.read(j.id, from).unwrap();
                dirty.extend(b.dirty_folders.iter().filter_map(|&f| j.folder_path(f)).map(|p| p.to_ascii_lowercase()));
                fresh.extend(b.fresh.iter().filter_map(|&f| j.folder_path(f)).map(|p| p.to_ascii_lowercase()));
                if b.next_usn == from {
                    j.release();
                    return (from, dirty, fresh);
                }
                from = b.next_usn;
            }
        };
        let (from, dirty, _) = seen(&mut j, start);
        assert!(dirty.iter().any(|p| want.ends_with(p.as_str())), "the temp folder's change was not seen");
        // A folder renamed while only a folder below it is known by path: later changes there have the new path.
        std::fs::create_dir_all(dir.join("app").join("src")).unwrap();
        let (from, dirty, fresh) = seen(&mut j, from);
        assert!(dirty.iter().any(|p| p.ends_with("\\app\\src")), "new folders are reported: {dirty:?}");
        assert!(!fresh.iter().any(|p| p.contains("\\app")), "but not as others in the place of old ones: {fresh:?}");
        std::fs::write(dir.join("app").join("src").join("a.rs"), b"x").unwrap();
        let (from, dirty, _) = seen(&mut j, from);
        assert!(dirty.iter().any(|p| p.ends_with("\\app\\src")), "{dirty:?}");
        std::fs::rename(dir.join("app"), dir.join("app2")).unwrap();
        std::fs::write(dir.join("app2").join("src").join("b.rs"), b"x").unwrap();
        let (from, dirty, fresh) = seen(&mut j, from);
        assert!(dirty.iter().any(|p| p.ends_with("\\app2\\src")), "the new path is found: {dirty:?}");
        assert!(!dirty.iter().any(|p| p.ends_with("\\app\\src")), "{dirty:?}");
        assert!(fresh.iter().any(|p| p.ends_with("\\app2")), "{fresh:?}");
        // A hard link made in another folder: that folder has a new name in it.
        std::fs::create_dir_all(dir.join("links")).unwrap();
        let (from, _, _) = seen(&mut j, from);
        std::fs::hard_link(dir.join("app2").join("src").join("b.rs"), dir.join("links").join("b.rs")).unwrap();
        let (from, dirty, _) = seen(&mut j, from);
        assert!(dirty.iter().any(|p| p.ends_with("\\links")), "the link's folder is reported: {dirty:?}");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!j.there(), "closed: nothing says so");
        assert!(j.read(j.id, from).is_ok() && j.there());
        // The end of what was read is a place in the journal as Windows gives it: a start must not take it for lost.
        assert!((j.first_usn..=j.next_usn).contains(&from), "{from} in {}..={}", j.first_usn, j.next_usn);
        assert!(matches!(j.read(j.id ^ 1, from), Err(JournalError::Lost)));
    }
}
