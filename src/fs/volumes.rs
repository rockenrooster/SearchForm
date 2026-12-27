//! The volumes of this PC, and StableBit DrivePool pools with their member disks.
//!
//! A pool (CoveFS) reports itself as NTFS but has no change journal, and its file IDs change on rename. Its files
//! really live on the member disks, in a hidden `PoolPart.<guid>` folder at each member's root, and those disks
//! are plain NTFS with journals. So a pool is read through its members (about 30 times faster than through the
//! pool) and kept current through the members' journals; duplicated files (on two members) show once.

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_FILES, GetLastError, INVALID_HANDLE_VALUE, MAX_PATH,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FindFirstVolumeW, FindNextVolumeW,
    FindVolumeClose, GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumeInformationW, GetVolumePathNamesForVolumeNameW,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

use super::scan::{is_pool_part, list_dir};
use crate::index::{ATTR_DIR, eq_fold, wtf8_lossy};
use crate::win::{from_wide, wide};

pub const DRIVE_REMOVABLE: u32 = 2;
pub const DRIVE_FIXED: u32 = 3;
pub const DRIVE_REMOTE: u32 = 4;

#[derive(Clone, Debug, Default)]
pub struct Volume {
    /// `\\?\Volume{guid}\`
    pub guid: String,
    /// Where it is mounted: `C:\`, or a folder.
    pub mounts: Vec<String>,
    pub label: String,
    pub fs: String,
    pub serial: u32,
    pub drive_type: u32,
    pub total: u64,
    pub free: u64,
    /// A StableBit DrivePool pool.
    pub pool: bool,
    /// `PoolPart.<guid>` folders at its root (it is a pool member).
    pub pool_parts: Vec<String>,
}

impl Volume {
    /// `C:` for a volume with a drive letter.
    pub fn letter(&self) -> Option<String> {
        self.mounts.iter().find(|m| m.len() == 3 && m.ends_with(":\\")).map(|m| m[..2].to_ascii_uppercase())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Member {
    /// `\\?\Volume{guid}\`
    pub volume: String,
    /// `PoolPart.<guid>`
    pub part: String,
    pub label: String,
}

impl Member {
    /// The member's folder, `\\?\Volume{guid}\PoolPart.x`.
    pub fn path(&self) -> String {
        format!("{}{}", self.volume, self.part)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Pool {
    /// `D:`
    pub letter: String,
    pub volume: String,
    pub label: String,
    pub members: Vec<Member>,
}

fn device_vendor_product(letter: &str) -> Option<(String, String)> {
    let path = wide(&format!("\\\\.\\{letter}"));
    // SAFETY: no access rights are asked for (a storage query needs none); the handle is closed below.
    let h = unsafe {
        CreateFileW(
            path.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return None;
    }
    // STORAGE_PROPERTY_QUERY { StorageDeviceProperty, PropertyStandardQuery }
    let query = [0u8; 12];
    let mut out = vec![0u8; 1024];
    let mut got = 0u32;
    // SAFETY: buffers of the stated sizes.
    let ok = unsafe {
        DeviceIoControl(
            h,
            0x002D_1400, // IOCTL_STORAGE_QUERY_PROPERTY
            query.as_ptr().cast(),
            query.len() as u32,
            out.as_mut_ptr().cast(),
            out.len() as u32,
            &mut got,
            std::ptr::null_mut(),
        )
    };
    // SAFETY: opened above.
    unsafe { CloseHandle(h) };
    if ok == 0 || got < 24 {
        return None;
    }
    let text = |off: usize| -> String {
        if off == 0 || off >= got as usize {
            return String::new();
        }
        let end = out[off..got as usize].iter().position(|&b| b == 0).map_or(got as usize, |p| off + p);
        String::from_utf8_lossy(&out[off..end]).trim().to_string()
    };
    let vendor = text(u32::from_le_bytes(out[12..16].try_into().unwrap()) as usize);
    let product = text(u32::from_le_bytes(out[16..20].try_into().unwrap()) as usize);
    Some((vendor, product))
}

/// Every volume Windows knows, mounted or not.
pub fn volumes() -> Vec<Volume> {
    let mut out = Vec::new();
    let mut name = [0u16; MAX_PATH as usize + 1];
    // SAFETY: the buffer length is passed; the search handle is closed below.
    let find = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
    if find == INVALID_HANDLE_VALUE {
        return out;
    }
    loop {
        let guid = from_wide(&name);
        out.push(describe(&guid));
        // SAFETY: as above.
        if unsafe { FindNextVolumeW(find, name.as_mut_ptr(), name.len() as u32) } == 0 {
            break;
        }
    }
    // SAFETY: opened above.
    unsafe { FindVolumeClose(find) };
    out
}

fn describe(guid: &str) -> Volume {
    let w = wide(guid);
    let mut v = Volume { guid: guid.to_string(), mounts: mounts_of(guid).unwrap_or_default(), ..Default::default() };
    // SAFETY: NUL-terminated root path.
    v.drive_type = unsafe { GetDriveTypeW(w.as_ptr()) };
    let (mut label, mut fs) = ([0u16; 261], [0u16; 261]);
    let (mut serial, mut maxc, mut flags) = (0u32, 0u32, 0u32);
    // SAFETY: buffers and their lengths.
    if unsafe {
        GetVolumeInformationW(
            w.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            &mut serial,
            &mut maxc,
            &mut flags,
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    } != 0
    {
        v.label = from_wide(&label);
        v.fs = from_wide(&fs);
        v.serial = serial;
    }
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: plain out-parameters.
    if unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) } != 0 {
        v.total = total;
        v.free = free;
    }
    if let Some(letter) = v.letter() {
        if let Some((vendor, product)) = device_vendor_product(&letter) {
            v.pool = vendor.eq_ignore_ascii_case("COVECUBE") || product.to_ascii_uppercase().starts_with("COVEFS");
        }
    }
    if !v.pool && v.fs == "NTFS" {
        if let Ok(l) = list_dir(v.guid.as_bytes(), &mut Vec::new()) {
            for it in &l.items {
                if it.meta.attr & ATTR_DIR != 0 && is_pool_part(l.name(it)) {
                    v.pool_parts.push(wtf8_lossy(l.name(it)));
                }
            }
        }
    }
    v
}

/// The volumes there are and where each is mounted (None: Windows couldn't say just then).
pub type Mounts = Vec<(String, Option<Vec<String>>)>;

/// [`Mounts`] now, from Windows' mount manager alone: cheap, and no disk is woken, so it can be looked at every few
/// seconds for a drive that came or went. None if the list isn't whole: a drive missing from it needn't be gone.
pub fn mounted() -> Option<Mounts> {
    let mut out = Vec::new();
    let mut name = [0u16; MAX_PATH as usize + 1];
    // SAFETY: as in `volumes`.
    let find = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
    if find == INVALID_HANDLE_VALUE {
        return None;
    }
    let whole = loop {
        let guid = from_wide(&name);
        let mounts = mounts_of(&guid);
        out.push((guid, mounts));
        // SAFETY: as in `volumes`.
        if unsafe { FindNextVolumeW(find, name.as_mut_ptr(), name.len() as u32) } == 0 {
            // SAFETY: plain call.
            break unsafe { GetLastError() } == ERROR_NO_MORE_FILES;
        }
    };
    // SAFETY: opened above.
    unsafe { FindVolumeClose(find) };
    out.sort();
    whole.then_some(out)
}

/// Is this letter (`E:`) one of the places where a volume is mounted?
fn at(mounts: &[String], letter: &str) -> bool {
    mounts.iter().any(|p| p.trim_end_matches('\\').eq_ignore_ascii_case(letter))
}

/// Has `volume` (any volume, if None) gone from this letter (`E:`) for certain?
pub fn gone(mounts: &Mounts, letter: &str, volume: Option<&str>) -> bool {
    !mounts.iter().any(|(v, m)| volume.is_none_or(|w| w == v) && m.as_ref().is_none_or(|m| at(m, letter)))
}

/// Is a volume at this letter (`E:`) for certain?
pub fn taken(mounts: &Mounts, letter: &str) -> bool {
    mounts.iter().any(|(_, m)| m.as_ref().is_some_and(|m| at(m, letter)))
}

/// Is this volume at this letter (`E:`) now? (Yes, if Windows can't say.)
pub fn is_at(volume: &str, letter: &str) -> bool {
    mounts_of(volume).is_none_or(|m| at(&m, letter))
}

/// What kind of drive is at this letter (`E:`): `DRIVE_FIXED`... (No disk is woken for that.)
pub fn drive_type(letter: &str) -> u32 {
    // SAFETY: a NUL-terminated path.
    unsafe { GetDriveTypeW(wide(&format!("{letter}\\")).as_ptr()) }
}

/// Where a volume is mounted: nowhere, if Windows doesn't know it any more; None if it couldn't say.
fn mounts_of(guid: &str) -> Option<Vec<String>> {
    let w = wide(guid);
    let mut paths = vec![0u16; 1024];
    loop {
        let mut len = 0u32;
        // SAFETY: buffer and its length.
        if unsafe { GetVolumePathNamesForVolumeNameW(w.as_ptr(), paths.as_mut_ptr(), paths.len() as u32, &mut len) } != 0 {
            return Some(paths[..len as usize].split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect());
        }
        // SAFETY: plain call.
        match unsafe { GetLastError() } {
            ERROR_MORE_DATA if len as usize > paths.len() => paths.resize(len as usize, 0),
            ERROR_FILE_NOT_FOUND => return Some(Vec::new()),
            _ => return None,
        }
    }
}

/// Is there a drive at this letter (`E:`) that can be read now (there, not locked, with a disc in it)?
pub fn readable(letter: &str) -> bool {
    let root = wide(&format!("{letter}\\"));
    // SAFETY: a NUL-terminated path; nothing is asked for but success.
    unsafe {
        GetVolumeInformationW(root.as_ptr(), std::ptr::null_mut(), 0, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), 0) != 0
    }
}

/// Top-level names of a folder (for matching pool parts to pools).
fn top_names(path: &str) -> Vec<Vec<u8>> {
    list_dir(path.as_bytes(), &mut Vec::new())
        .map(|l| l.items.iter().map(|it| l.name(it).to_vec()).collect())
        .unwrap_or_default()
}

/// Pools with their members. A member's pool part belongs to the pool whose root shows its top-level folders
/// (every pool part holds a slice of its pool's tree); with one pool, every part is that pool's.
pub fn pools(vols: &[Volume]) -> Vec<Pool> {
    let mut pools: Vec<Pool> = vols
        .iter()
        .filter(|v| v.pool)
        .filter_map(|v| Some(Pool { letter: v.letter()?, volume: v.guid.clone(), label: v.label.clone(), members: Vec::new() }))
        .collect();
    if pools.is_empty() {
        return pools;
    }
    let roots: Vec<Vec<Vec<u8>>> = pools.iter().map(|p| top_names(&format!("{}\\", p.letter))).collect();
    for v in vols.iter().filter(|v| !v.pool_parts.is_empty()) {
        for part in &v.pool_parts {
            let member = Member { volume: v.guid.clone(), part: part.clone(), label: v.label.clone() };
            let names = top_names(&member.path());
            let best = if pools.len() == 1 {
                Some(0)
            } else {
                // The pool showing the most of this part's names; if several do, the one whose folders of those
                // names hold the most of what the part's hold (two pools with a `Backups` each).
                let shared = |root: &[Vec<u8>]| names.iter().filter(|n| root.iter().any(|r| eq_fold(r, n))).cloned().collect::<Vec<_>>();
                let scores: Vec<usize> = roots.iter().map(|root| shared(root).len()).collect();
                let top = *scores.iter().max().unwrap_or(&0);
                let deeper = |i: usize| -> usize {
                    let inside = |base: &str| -> std::collections::HashSet<Vec<u8>> {
                        shared(&roots[i])
                            .iter()
                            .flat_map(|n| {
                                let f = wtf8_lossy(n);
                                top_names(&format!("{base}\\{f}")).into_iter().map(move |c| format!("{f}\\{}", wtf8_lossy(&c)).to_lowercase().into_bytes())
                            })
                            .collect()
                    };
                    inside(&member.path()).intersection(&inside(&pools[i].letter)).count()
                };
                let tied: Vec<usize> = (0..scores.len()).filter(|&i| top > 0 && scores[i] == top).collect();
                if tied.len() < 2 { tied.first().copied() } else { tied.into_iter().min_by_key(|&i| std::cmp::Reverse(deeper(i))) }
            };
            if let Some(i) = best {
                pools[i].members.push(member);
            }
        }
    }
    pools
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On this PC's real volumes: C: is plain NTFS; any pool has members, none of which has a drive letter.
    #[test]
    fn this_pcs_volumes() {
        let vols = volumes();
        let c = vols.iter().find(|v| v.letter().as_deref() == Some("C:")).expect("C:");
        assert!(!c.pool);
        assert_eq!(c.drive_type, DRIVE_FIXED);
        for p in pools(&vols) {
            eprintln!("pool {} ({}): {:?}", p.letter, p.label, p.members.iter().map(|m| &m.label).collect::<Vec<_>>());
            assert!(!p.members.is_empty(), "pool {} has no members", p.letter);
        }
        let mounts = mounted().expect("the mount manager's list");
        assert!(!gone(&mounts, "c:", Some(&c.guid)) && !gone(&mounts, "C:", None), "{mounts:?}");
        assert!(is_at(&c.guid, "c:") && !is_at(&c.guid, "1:") && !is_at(r"\\?\Volume{00000000-0000-0000-0000-000000000000}\", "C:"));
        assert_eq!((drive_type("C:"), drive_type("1:")), (DRIVE_FIXED, 1));
    }

    /// A drive is only gone if the mount manager says so.
    #[test]
    fn gone_for_certain() {
        let at = |v: &str, m: &[&str]| (v.to_string(), Some(m.iter().map(|s| s.to_string()).collect::<Vec<_>>()));
        let mounts = vec![at("a", &["E:\\", "C:\\mnt\\"]), at("b", &["F:\\"]), at("c", &[])];
        assert!(!gone(&mounts, "E:", Some("a")) && !gone(&mounts, "e:", None));
        assert!(gone(&mounts, "E:", Some("b")), "another volume is at this letter");
        assert!(gone(&mounts, "F:", Some("a")), "it has another letter now");
        assert!(gone(&mounts, "G:", None) && gone(&mounts, "E:", Some("c")) && gone(&mounts, "E:", Some("d")));
        // One that Windows couldn't name isn't known to have gone, nor is the letter known to be free.
        let unsure = vec![("a".to_string(), None), at("b", &["F:\\"])];
        assert!(!gone(&unsure, "E:", Some("a")) && !gone(&unsure, "E:", None));
        assert!(gone(&unsure, "E:", Some("b")));
        assert!(taken(&mounts, "e:") && taken(&unsure, "F:") && !taken(&mounts, "G:") && !taken(&unsure, "E:"));
    }
}
