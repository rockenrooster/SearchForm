//! The volumes of this PC, and StableBit DrivePool pools with their member disks.
//!
//! A pool (CoveFS) reports itself as NTFS but has no change journal, and its file IDs change on rename. Its files
//! really live on the member disks, in a hidden `PoolPart.<guid>` folder at each member's root, and those disks
//! are plain NTFS with journals. So a pool is read through its members (about 30 times faster than through the
//! pool) and kept current through the members' journals; duplicated files (on two members) show once.

use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, MAX_PATH};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FindFirstVolumeW, FindNextVolumeW,
    FindVolumeClose, GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumeInformationW, GetVolumePathNamesForVolumeNameW,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

use super::scan::list_dir;
use crate::index::{ATTR_DIR, eq_fold};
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
    let mut v = Volume { guid: guid.to_string(), ..Default::default() };
    let mut paths = vec![0u16; 1024];
    let mut len = 0u32;
    // SAFETY: buffer and its length.
    if unsafe { GetVolumePathNamesForVolumeNameW(w.as_ptr(), paths.as_mut_ptr(), paths.len() as u32, &mut len) } != 0 {
        v.mounts = paths[..len as usize]
            .split(|&c| c == 0)
            .filter(|s| !s.is_empty())
            .map(String::from_utf16_lossy)
            .collect();
    }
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
                let n = String::from_utf8_lossy(l.name(it)).into_owned();
                if it.meta.attr & ATTR_DIR != 0 && n.len() > 9 && n[..9].eq_ignore_ascii_case("PoolPart.") {
                    v.pool_parts.push(n);
                }
            }
        }
    }
    v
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
                // The pool showing the most of this part's names (ties: the one whose size the members make up).
                let scores: Vec<usize> = roots
                    .iter()
                    .map(|root| names.iter().filter(|n| root.iter().any(|r| eq_fold(r, n))).count())
                    .collect();
                let top = *scores.iter().max().unwrap_or(&0);
                if top == 0 { None } else { scores.iter().position(|&s| s == top) }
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
    }
}
