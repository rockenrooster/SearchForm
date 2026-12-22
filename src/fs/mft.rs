//! Reading an NTFS volume's master file table directly, as Everything does: one sequential read of the MFT gives
//! every file and folder with its name, parent, size, dates and attributes. Listing folders one at a time costs
//! about 0.1 ms per folder; this costs a few seconds for millions of files. It needs a volume handle, which only
//! an administrator (or the SearchForm service) can open.
//!
//! The parser works on anything that reads bytes at an offset ([`Device`]), so tests run it on NTFS images.

use std::io;

use rayon::prelude::*;

use super::scan::{Item, Listing, Tree};
use crate::index::{ATTR_DIR, Meta, NONE, eq_fold, push_wtf8};

/// Something that reads bytes at an offset: a volume handle, or an image file in tests.
pub trait Device: Sync {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
}

impl Device for std::fs::File {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        use std::os::windows::fs::FileExt;
        let mut done = 0;
        while done < buf.len() {
            let n = self.seek_read(&mut buf[done..], offset + done as u64)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            done += n;
        }
        Ok(())
    }
}

/// A volume opened for reading its sectors (administrators and the service only).
pub struct VolumeDevice(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: reads at explicit offsets; the handle is shared read-only between threads.
unsafe impl Sync for VolumeDevice {}
unsafe impl Send for VolumeDevice {}

impl VolumeDevice {
    /// `volume` is `\\?\Volume{guid}\` or `C:`.
    pub fn open(volume: &str) -> io::Result<VolumeDevice> {
        use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FILE_FLAG_NO_BUFFERING, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        };
        let v = volume.trim_end_matches('\\');
        let path = if v.len() == 2 && v.ends_with(':') { format!("\\\\.\\{v}") } else { v.to_string() };
        let w: Vec<u16> = path.encode_utf16().chain([0]).collect();
        // SAFETY: NUL-terminated path; closed in Drop.
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_NO_BUFFERING,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(VolumeDevice(h))
    }

    fn read_direct(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        use windows_sys::Win32::Storage::FileSystem::ReadFile;
        use windows_sys::Win32::System::IO::OVERLAPPED;
        let mut done = 0usize;
        while done < buf.len() {
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            let at = offset + done as u64;
            ov.Anonymous.Anonymous.Offset = at as u32;
            ov.Anonymous.Anonymous.OffsetHigh = (at >> 32) as u32;
            let mut got = 0u32;
            let want = (buf.len() - done).min(1 << 30) as u32;
            // SAFETY: a synchronous handle; the OVERLAPPED only carries the offset.
            if unsafe { ReadFile(self.0, buf[done..].as_mut_ptr(), want, &mut got, &mut ov) } == 0 {
                return Err(io::Error::last_os_error());
            }
            if got == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            done += got as usize;
        }
        Ok(())
    }
}

impl Drop for VolumeDevice {
    fn drop(&mut self) {
        // SAFETY: opened in `open`.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

impl Device for VolumeDevice {
    /// Unbuffered reads must be sector-aligned in offset, length and memory: anything else goes through an
    /// aligned bounce buffer.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        const A: u64 = 4096;
        if offset.is_multiple_of(A) && (buf.len() as u64).is_multiple_of(A) && (buf.as_ptr() as u64).is_multiple_of(A) {
            return self.read_direct(offset, buf);
        }
        let start = offset / A * A;
        let end = (offset + buf.len() as u64).div_ceil(A) * A;
        let mut tmp = AlignedBuf::new((end - start) as usize);
        self.read_direct(start, tmp.as_mut())?;
        let skip = (offset - start) as usize;
        buf.copy_from_slice(&tmp.as_mut()[skip..skip + buf.len()]);
        Ok(())
    }
}

/// One name of one file or folder (a file with hard links has several).
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub record: u32,
    pub parent: u32,
    pub parent_seq: u16,
    pub name_start: u32,
    pub name_len: u32,
    pub meta: Meta,
}

#[derive(Default)]
pub struct Scan {
    pub names: Vec<u8>,
    pub entries: Vec<Entry>,
    /// Sequence number of each record (a parent reference must carry its parent's current one).
    pub seq: Vec<u16>,
    pub records: u64,
}

impl Scan {
    /// Every entry with its name.
    pub fn entries_named(&self) -> impl Iterator<Item = (&[u8], &Entry)> {
        self.entries.iter().map(|e| (self.name(e), e))
    }

    pub fn name(&self, e: &Entry) -> &[u8] {
        &self.names[e.name_start as usize..(e.name_start + e.name_len) as usize]
    }
}

struct Geometry {
    cluster: u64,
    record: usize,
    sector: usize,
    mft_lcn: u64,
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("NTFS: {what}"))
}

fn geometry(boot: &[u8]) -> io::Result<Geometry> {
    if &boot[3..11] != b"NTFS    " {
        return Err(bad("not an NTFS volume"));
    }
    let sector = u16_at(boot, 0x0B) as u64;
    let spc_raw = boot[0x0D];
    let spc = if spc_raw > 0x80 { 1u64 << (256 - spc_raw as u32) } else { spc_raw as u64 };
    let cluster = sector * spc;
    let cpr = boot[0x40] as i8;
    let record = if cpr > 0 { cpr as u64 * cluster } else { 1u64 << (-(cpr as i32)) as u32 };
    if !(256..=65536).contains(&sector) || cluster == 0 || !(256..=65536).contains(&record) {
        return Err(bad("odd geometry"));
    }
    Ok(Geometry { cluster, record: record as usize, sector: sector as usize, mft_lcn: u64_at(boot, 0x30) })
}

/// Applies the update sequence fix-ups in place; false if the record is torn. They end every 512 bytes, whatever the
/// disk's sector size (on a 4K-native disk each record has eight in one sector).
fn fixup(rec: &mut [u8]) -> bool {
    const STRIDE: usize = 512;
    let usa_off = u16_at(rec, 4) as usize;
    let usa_count = u16_at(rec, 6) as usize;
    if usa_count < 2 || usa_off + usa_count * 2 > rec.len() || (usa_count - 1) * STRIDE > rec.len() {
        return false;
    }
    let usn = u16_at(rec, usa_off);
    for i in 1..usa_count {
        let end = i * STRIDE - 2;
        if u16_at(rec, end) != usn {
            return false;
        }
        let fix = u16_at(rec, usa_off + i * 2);
        rec[end..end + 2].copy_from_slice(&fix.to_le_bytes());
    }
    true
}

/// A mapping-pairs run list: (start VCN, LCN or None for sparse, length in clusters).
fn runs(attr: &[u8]) -> Vec<(u64, Option<u64>, u64)> {
    let mut out = Vec::new();
    if attr.len() < 0x40 {
        return out;
    }
    let mut vcn = u64_at(attr, 0x10);
    let mut p = u16_at(attr, 0x20) as usize;
    let mut lcn: i64 = 0;
    while p < attr.len() && attr[p] != 0 {
        let h = attr[p];
        let (ls, os) = ((h & 0x0F) as usize, (h >> 4) as usize);
        if ls == 0 || ls > 8 || os > 8 || p + 1 + ls + os > attr.len() {
            break;
        }
        let mut len = 0u64;
        for i in 0..ls {
            len |= (attr[p + 1 + i] as u64) << (8 * i);
        }
        let mut off: i64 = 0;
        for i in 0..os {
            off |= (attr[p + 1 + ls + i] as i64) << (8 * i);
        }
        if os > 0 && attr[p + ls + os] & 0x80 != 0 {
            off |= -1i64 << (8 * os); // sign-extend
        }
        let l = if os == 0 {
            None
        } else {
            lcn += off;
            Some(lcn as u64)
        };
        out.push((vcn, l, len));
        vcn += len;
        p += 1 + ls + os;
    }
    out
}

/// What one record says (an extension record's names and size belong to its base record).
#[derive(Default)]
struct Parsed {
    base: u32,
    in_use: bool,
    dir: bool,
    seq: u16,
    si: Option<(u64, u64, u32)>, // created, modified, attributes
    data_size: Option<u64>,
    names: Vec<(u64, u8, Vec<u16>)>, // parent reference, namespace, name
    /// For record 0: the $DATA runs (and attribute-list pointers to other records holding more of them).
    data_runs: Vec<(u64, Option<u64>, u64)>,
    data_total: Option<u64>,
    list_refs: Vec<u32>,
}

fn parse_record(rec: &[u8], want_runs: bool) -> Parsed {
    let mut p = Parsed::default();
    if &rec[0..4] != b"FILE" {
        return p;
    }
    let flags = u16_at(rec, 0x16);
    p.in_use = flags & 1 != 0;
    p.dir = flags & 2 != 0;
    p.seq = u16_at(rec, 0x10);
    p.base = (u64_at(rec, 0x20) & 0xFFFF_FFFF_FFFF) as u32;
    if !p.in_use {
        return p;
    }
    let used = (u32_at(rec, 0x18) as usize).min(rec.len());
    let mut a = u16_at(rec, 0x14) as usize;
    while a + 16 <= used {
        let ty = u32_at(rec, a);
        if ty == 0xFFFF_FFFF {
            break;
        }
        let len = u32_at(rec, a + 4) as usize;
        if len < 16 || a + len > used {
            break;
        }
        let attr = &rec[a..a + len];
        let non_resident = attr[8] != 0;
        let name_len = attr[9];
        let value = |attr: &[u8]| -> Option<(usize, usize)> {
            if non_resident || attr.len() < 0x18 {
                return None;
            }
            let vl = u32_at(attr, 0x10) as usize;
            let vo = u16_at(attr, 0x14) as usize;
            (vo + vl <= attr.len()).then_some((vo, vl))
        };
        match ty {
            0x10 => {
                if let Some((vo, vl)) = value(attr) {
                    if vl >= 0x24 {
                        let v = &attr[vo..vo + vl];
                        p.si = Some((u64_at(v, 0), u64_at(v, 8), u32_at(v, 0x20)));
                    }
                }
            }
            0x20 if want_runs => {
                // The attribute list: which records hold the rest of $MFT's $DATA.
                let list: Option<Vec<u8>> = value(attr).map(|(vo, vl)| attr[vo..vo + vl].to_vec());
                if let Some(list) = list {
                    let mut q = 0;
                    while q + 0x1A <= list.len() {
                        let t = u32_at(&list, q);
                        let l = u16_at(&list, q + 4) as usize;
                        if l == 0 {
                            break;
                        }
                        let seg = (u64_at(&list, q + 0x10) & 0xFFFF_FFFF_FFFF) as u32;
                        if t == 0x80 && list[q + 6] == 0 && seg != 0 {
                            p.list_refs.push(seg);
                        }
                        q += l;
                    }
                }
            }
            0x30 => {
                if let Some((vo, vl)) = value(attr) {
                    if vl >= 0x42 {
                        let v = &attr[vo..vo + vl];
                        let n = v[0x40] as usize;
                        if 0x42 + n * 2 <= v.len() {
                            let name: Vec<u16> = (0..n).map(|i| u16_at(v, 0x42 + i * 2)).collect();
                            p.names.push((u64_at(v, 0), v[0x41], name));
                        }
                    }
                }
            }
            0x80 if name_len == 0 => {
                if non_resident {
                    if attr.len() >= 0x40 && u64_at(attr, 0x10) == 0 {
                        p.data_size = Some(u64_at(attr, 0x30));
                        if want_runs {
                            p.data_total = Some(u64_at(attr, 0x30));
                        }
                    }
                    if want_runs {
                        p.data_runs.extend(runs(attr));
                    }
                } else if let Some((_, vl)) = value(attr) {
                    p.data_size = Some(vl as u64);
                }
            }
            _ => {}
        }
        a += len;
    }
    p
}

/// Byte ranges of the MFT on the volume: (volume offset, length), in record order.
fn mft_extents(dev: &dyn Device, g: &Geometry) -> io::Result<(Vec<(u64, u64)>, u64)> {
    let mut rec0 = vec![0u8; g.record.max(g.sector)];
    dev.read_at(g.mft_lcn * g.cluster, &mut rec0)?;
    let rec0 = &mut rec0[..g.record];
    if !fixup(rec0) {
        return Err(bad("$MFT record is damaged"));
    }
    let p0 = parse_record(rec0, true);
    let total = p0.data_total.ok_or_else(|| bad("$MFT has no data"))?;
    let mut all_runs = p0.data_runs;
    // A fragmented $MFT keeps more runs in other records, which lie inside the runs already known.
    for r in p0.list_refs {
        let off = r as u64 * g.record as u64;
        let Some(vol) = map_offset(&all_runs, g.cluster, off) else { continue };
        let mut buf = vec![0u8; g.record.max(g.sector)];
        dev.read_at(vol, &mut buf)?;
        let rec = &mut buf[..g.record];
        if fixup(rec) {
            all_runs.extend(parse_record(rec, true).data_runs);
        }
    }
    all_runs.sort_by_key(|r| r.0);
    all_runs.dedup_by_key(|r| r.0);
    let mut out = Vec::new();
    let mut covered = 0u64;
    for (vcn, lcn, len) in all_runs {
        let start = vcn * g.cluster;
        if start >= total {
            break;
        }
        let bytes = (len * g.cluster).min(total - start);
        if let Some(l) = lcn {
            out.push((l * g.cluster, bytes));
        } else {
            out.push((u64::MAX, bytes)); // sparse: nothing to read (never in a real $MFT)
        }
        covered += bytes;
    }
    if covered < total {
        return Err(bad("$MFT runs end early"));
    }
    Ok((out, total))
}

fn map_offset(runs: &[(u64, Option<u64>, u64)], cluster: u64, off: u64) -> Option<u64> {
    for &(vcn, lcn, len) in runs {
        let (s, e) = (vcn * cluster, (vcn + len) * cluster);
        if off >= s && off < e {
            return lcn.map(|l| l * cluster + (off - s));
        }
    }
    None
}

/// Reads every record. `progress` gets the records read so far.
pub fn read(dev: &dyn Device, progress: &dyn Fn(u64)) -> io::Result<Scan> {
    let mut boot = vec![0u8; 4096];
    dev.read_at(0, &mut boot[..512])?;
    let g = geometry(&boot)?;
    let (extents, total) = mft_extents(dev, &g)?;
    let records = total / g.record as u64;
    if records > u32::MAX as u64 / 2 {
        return Err(bad("too many records"));
    }
    let n = records as usize;
    let mut seq = vec![0u16; n];
    let mut dir = vec![false; n];
    let mut in_use = vec![false; n];
    let mut si = vec![(0u64, 0u64, 0u32); n];
    let mut size = vec![0u64; n];
    let mut names: Vec<(u32, u64, Vec<u16>)> = Vec::new(); // record, parent reference, name

    const CHUNK: usize = 4 << 20;
    let mut buf = AlignedBuf::new(CHUNK);
    let mut rec_no: usize = 0;
    for (vol_off, len) in extents {
        let mut done = 0u64;
        while done < len {
            let this = ((len - done) as usize).min(CHUNK);
            let first = rec_no;
            let count = this / g.record;
            if vol_off != u64::MAX {
                // Reads stay sector-aligned: extents are cluster multiples and the chunk is a power of two.
                let read_len = this.div_ceil(g.sector) * g.sector;
                dev.read_at(vol_off + done, &mut buf.as_mut()[..read_len])?;
            } else {
                buf.as_mut()[..this].fill(0);
            }
            let parsed: Vec<Parsed> = buf.as_mut()[..count * g.record]
                .par_chunks_mut(g.record)
                .map(|rec| if fixup(rec) { parse_record(rec, false) } else { Parsed::default() })
                .collect();
            for (i, p) in parsed.into_iter().enumerate() {
                let r = first + i;
                if r >= n || !p.in_use {
                    continue;
                }
                let owner = if p.base == 0 { r } else { p.base as usize };
                if owner >= n {
                    continue;
                }
                if p.base == 0 {
                    in_use[r] = true;
                    dir[r] = p.dir;
                    seq[r] = p.seq;
                    if let Some(s) = p.si {
                        si[r] = s;
                    }
                }
                if let Some(d) = p.data_size {
                    size[owner] = d;
                }
                for (parent, ns, name) in p.names {
                    if ns != 2 {
                        names.push((owner as u32, parent, name)); // DOS 8.3 names are skipped
                    }
                }
            }
            rec_no += count;
            done += this as u64;
            progress(rec_no as u64);
        }
    }

    let mut scan = Scan { seq, records, ..Default::default() };
    scan.entries.reserve(names.len());
    for (r, parent, name) in names {
        let ri = r as usize;
        // Records 0-15 are NTFS's own ($MFT, $Bitmap, ...) except 5, the root folder; their names never show.
        if !in_use[ri] || (ri < 16 && ri != 5) {
            continue;
        }
        let (created, modified, attr) = si[ri];
        let mut attr = attr & !ATTR_DIR;
        if dir[ri] {
            attr |= ATTR_DIR;
        }
        let start = scan.names.len() as u32;
        push_wtf8(&mut scan.names, &name);
        scan.entries.push(Entry {
            record: r,
            parent: (parent & 0xFFFF_FFFF_FFFF) as u32,
            parent_seq: (parent >> 48) as u16,
            name_start: start,
            name_len: scan.names.len() as u32 - start,
            meta: Meta { size: if dir[ri] { 0 } else { size[ri] }, mtime: modified, ctime: created, attr },
        });
    }
    Ok(scan)
}

/// The record of the folder at `path` below the root (`\PoolPart.x`), case-insensitively.
pub fn find_folder(scan: &Scan, path: &str) -> Option<u32> {
    let mut cur = 5u32;
    for part in path.split('\\').filter(|p| !p.is_empty()) {
        cur = scan
            .entries
            .iter()
            .find(|e| e.parent == cur && e.meta.attr & ATTR_DIR != 0 && eq_fold(scan.name(e), part.as_bytes()))?
            .record;
    }
    Some(cur)
}

/// The tree below folder record `top` (5 = the volume's root), as listings for [`super::scan::add_tree`].
pub fn tree(scan: &Scan, top: u32) -> Tree {
    let n = scan.seq.len();
    // Children by parent record (counting sort).
    let mut start = vec![0u32; n + 1];
    for e in &scan.entries {
        if (e.parent as usize) < n {
            start[e.parent as usize + 1] += 1;
        }
    }
    for i in 0..n {
        start[i + 1] += start[i];
    }
    let mut fill = start.clone();
    let mut kids = vec![0u32; start[n] as usize];
    for (i, e) in scan.entries.iter().enumerate() {
        let p = e.parent as usize;
        if p < n {
            kids[fill[p] as usize] = i as u32;
            fill[p] += 1;
        }
    }
    let mut tree = Tree::default();
    let mut todo = vec![(top, 0u32)]; // (folder record, listing id)
    tree.listings.push(Listing::default());
    while let Some((folder, li)) = todo.pop() {
        let f = folder as usize;
        let mut listing = Listing::default();
        for &ki in &kids[start[f] as usize..start[f + 1] as usize] {
            let e = &scan.entries[ki as usize];
            // A reference to an older use of this record (the folder was deleted and the record reused) is stale.
            if e.parent_seq != scan.seq[f] || e.record == folder {
                continue;
            }
            let name = scan.name(e);
            let name_start = listing.names.len() as u32;
            listing.names.extend_from_slice(name);
            let mut item = Item { name_start, name_len: name.len() as u32, meta: e.meta, child: NONE, link: false };
            // Into every folder, reparse points too: a junction or link has no records under it, a cloud folder
            // (OneDrive) has its files.
            if e.meta.attr & ATTR_DIR != 0 {
                item.child = tree.listings.len() as u32;
                tree.listings.push(Listing::default());
                todo.push((e.record, item.child));
            }
            listing.items.push(item);
        }
        tree.entries += listing.items.len() as u64;
        tree.listings[li as usize] = listing;
    }
    tree
}

/// A heap buffer aligned for unbuffered volume reads.
struct AlignedBuf {
    ptr: *mut u8,
    len: usize,
}

impl AlignedBuf {
    fn new(len: usize) -> AlignedBuf {
        let layout = std::alloc::Layout::from_size_align(len, 4096).unwrap();
        // SAFETY: non-zero size.
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        assert!(!ptr.is_null(), "out of memory");
        AlignedBuf { ptr, len }
    }

    fn as_mut(&mut self) -> &mut [u8] {
        // SAFETY: owned allocation of `len` bytes.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { std::alloc::dealloc(self.ptr, std::alloc::Layout::from_size_align(self.len, 4096).unwrap()) }
    }
}

// SAFETY: the buffer is plain memory owned by one reader at a time.
unsafe impl Send for AlignedBuf {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_lists() {
        // 0x21: 1-byte length, 2-byte offset. Runs: 0x18 clusters at 0x5634, then 0x10 at -0x10 (sign), then sparse.
        let mut attr = vec![0u8; 0x40];
        attr[0x20] = 0x40;
        attr.extend_from_slice(&[0x21, 0x18, 0x34, 0x56, 0x21, 0x10, 0xF0, 0xFF, 0x01, 0x05, 0x00]);
        let r = runs(&attr);
        assert_eq!(r, vec![(0, Some(0x5634), 0x18), (0x18, Some(0x5624), 0x10), (0x28, None, 5)]);
    }

    #[test]
    fn fixups() {
        let mut rec = vec![0u8; 1024];
        rec[4] = 0x30; // USA at 0x30
        rec[6] = 3; // USN + 2 sectors
        rec[0x30..0x32].copy_from_slice(&7u16.to_le_bytes());
        rec[0x32..0x34].copy_from_slice(&0xAAAAu16.to_le_bytes());
        rec[0x34..0x36].copy_from_slice(&0xBBBBu16.to_le_bytes());
        rec[510..512].copy_from_slice(&7u16.to_le_bytes());
        rec[1022..1024].copy_from_slice(&7u16.to_le_bytes());
        assert!(fixup(&mut rec));
        assert_eq!(u16_at(&rec, 510), 0xAAAA);
        assert_eq!(u16_at(&rec, 1022), 0xBBBB);
        rec[510] = 0;
        rec[0x30] = 9;
        assert!(!fixup(&mut rec));
        // A 4 KB record of a 4K-native disk: nine entries (the number and eight fix-ups), one every 512 bytes.
        let mut rec = vec![0u8; 4096];
        rec[4] = 0x30;
        rec[6] = 9;
        for i in 0..9 {
            rec[0x30 + 2 * i] = if i == 0 { 5 } else { 0xC0 + i as u8 };
        }
        for i in 1..9 {
            rec[i * 512 - 2] = 5;
        }
        assert!(fixup(&mut rec));
        assert_eq!((rec[510], rec[4094]), (0xC1, 0xC8));
    }

    /// Set SEARCHFORM_NTFS_IMAGE to an NTFS image and SEARCHFORM_NTFS_EXPECT to `find -printf '%y %s %P\n'` of its
    /// contents (scripts\make-ntfs-image.sh makes both); the tree read from the image must match.
    #[test]
    fn reads_an_ntfs_image() {
        let (Ok(img), Ok(expect)) = (std::env::var("SEARCHFORM_NTFS_IMAGE"), std::env::var("SEARCHFORM_NTFS_EXPECT")) else {
            eprintln!("SEARCHFORM_NTFS_IMAGE not set: skipped");
            return;
        };
        let f = std::fs::File::open(&img).unwrap();
        let scan = read(&f, &|_| {}).unwrap();
        let t = tree(&scan, 5);
        let mut idx = crate::index::Index::new();
        let r = idx.add_root("X:", Meta { attr: ATTR_DIR, ..Default::default() });
        super::super::scan::add_tree(&mut idx, r, &t);
        let mut got: Vec<String> = (1..idx.len() as u32)
            .map(|e| {
                let p = idx.path(e);
                let rel = p.strip_prefix("X:\\").unwrap().replace('\\', "/");
                let kind = if idx.is_dir(e) { 'd' } else { 'f' };
                let size = if idx.is_dir(e) { 0 } else { idx.size(e) };
                format!("{kind} {size} {rel}")
            })
            .collect();
        got.sort();
        let mut want: Vec<String> = std::fs::read_to_string(&expect)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let mut p = l.splitn(3, ' ');
                let (kind, size, rel) = (p.next().unwrap(), p.next().unwrap(), p.next().unwrap());
                let size = if kind == "d" { "0" } else { size };
                format!("{kind} {size} {rel}")
            })
            .filter(|l| !l.ends_with(" .") && !l.contains("System Volume Information") && !l.contains("$RECYCLE.BIN"))
            .collect();
        want.sort();
        got.retain(|l| !l.contains("System Volume Information") && !l.contains("$RECYCLE.BIN"));
        assert_eq!(got.len(), want.len(), "entry count");
        assert_eq!(got, want);
        assert!(find_folder(&scan, r"\Users\Alex").is_some());
    }
}

// ---- the SearchForm service: reads MFTs for a program without administrator rights ----

/// The service's pipe. Only local, interactive users may connect (see the service's security descriptor).
pub const PIPE: &str = r"\\.\pipe\SearchForm.MFT";
const WIRE_MAGIC: &[u8; 8] = b"SFMFT\x00\x00\x01";
/// Bumped when the request or reply changes; an older service is then bypassed (folders are listed instead).
pub const WIRE_VERSION: u32 = 1;

fn put_u16(w: &mut impl io::Write, v: u16) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}
fn put_u32(w: &mut impl io::Write, v: u32) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}
fn put_u64(w: &mut impl io::Write, v: u64) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}
fn get<const N: usize>(r: &mut impl io::Read) -> io::Result<[u8; N]> {
    let mut b = [0u8; N];
    r.read_exact(&mut b)?;
    Ok(b)
}

/// Writes a scan in the service's reply format.
pub fn write_scan(w: &mut impl io::Write, scan: &Scan) -> io::Result<()> {
    put_u64(w, scan.records)?;
    put_u64(w, scan.seq.len() as u64)?;
    for &s in &scan.seq {
        put_u16(w, s)?;
    }
    put_u64(w, scan.names.len() as u64)?;
    w.write_all(&scan.names)?;
    put_u64(w, scan.entries.len() as u64)?;
    for e in &scan.entries {
        put_u32(w, e.record)?;
        put_u32(w, e.parent)?;
        put_u16(w, e.parent_seq)?;
        put_u32(w, e.name_start)?;
        put_u32(w, e.name_len)?;
        put_u64(w, e.meta.size)?;
        put_u64(w, e.meta.mtime)?;
        put_u64(w, e.meta.ctime)?;
        put_u32(w, e.meta.attr)?;
    }
    Ok(())
}

/// Reads a scan written by [`write_scan`], checking every length against what follows.
pub fn read_scan(r: &mut impl io::Read) -> io::Result<Scan> {
    let records = u64::from_le_bytes(get(r)?);
    let n = u64::from_le_bytes(get(r)?) as usize;
    if n > (1 << 31) || records > (1 << 32) {
        return Err(bad("reply too large"));
    }
    let mut seq = Vec::with_capacity(n);
    for _ in 0..n {
        seq.push(u16::from_le_bytes(get(r)?));
    }
    let nl = u64::from_le_bytes(get(r)?) as usize;
    if nl > u32::MAX as usize {
        return Err(bad("reply too large"));
    }
    let mut names = vec![0u8; nl];
    io::Read::read_exact(r, &mut names)?;
    let ne = u64::from_le_bytes(get(r)?) as usize;
    if ne > (1 << 31) {
        return Err(bad("reply too large"));
    }
    let mut entries = Vec::with_capacity(ne);
    for _ in 0..ne {
        let e = Entry {
            record: u32::from_le_bytes(get(r)?),
            parent: u32::from_le_bytes(get(r)?),
            parent_seq: u16::from_le_bytes(get(r)?),
            name_start: u32::from_le_bytes(get(r)?),
            name_len: u32::from_le_bytes(get(r)?),
            meta: Meta {
                size: u64::from_le_bytes(get(r)?),
                mtime: u64::from_le_bytes(get(r)?),
                ctime: u64::from_le_bytes(get(r)?),
                attr: u32::from_le_bytes(get(r)?),
            },
        };
        if (e.name_start as usize + e.name_len as usize) > names.len() || e.record as usize >= n.max(1) {
            return Err(bad("reply out of range"));
        }
        entries.push(e);
    }
    Ok(Scan { names, entries, seq, records })
}

/// Only `\\?\Volume{guid}\` and `X:` name a volume the service will read.
pub fn valid_volume(v: &str) -> bool {
    let b = v.as_bytes();
    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return true;
    }
    let Some(g) = v.strip_prefix(r"\\?\Volume{").and_then(|g| g.strip_suffix(r"}\")) else { return false };
    g.len() == 36 && g.bytes().enumerate().all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) { c == b'-' } else { c.is_ascii_hexdigit() })
}

/// One folder, for a user who may not open it: what is in it (`\Users\x`), or the path of the one with an ID (`#` and the
/// ID in hexadecimal), as a scan with these entries or just a name. It tells no more than the volume's MFT does.
fn folder(volume: &str, what: &str) -> io::Result<Scan> {
    if let Some(id) = what.strip_prefix('#') {
        let id = u64::from_str_radix(id, 16).map_err(|_| bad("bad folder ID"))?;
        return Ok(Scan { names: super::journal::path_on_volume(volume, id)?.into_bytes(), ..Default::default() });
    }
    let l = super::scan::list_on_volume(volume, what)?;
    let entry = |it: &Item| Entry { record: 0, parent: 0, parent_seq: it.link as u16, name_start: it.name_start, name_len: it.name_len, meta: it.meta };
    Ok(Scan { entries: l.items.iter().map(entry).collect(), names: l.names, ..Default::default() })
}

/// The service's side of one request: `magic, version, volume` in (or `volume|folder`, see [`folder`], which services
/// before 0.1.0.3 refuse), `0 + scan` or `1 + message` out.
pub fn serve(stream: &mut (impl io::Read + io::Write)) -> io::Result<()> {
    let magic: [u8; 8] = get(stream)?;
    let version = u32::from_le_bytes(get(stream)?);
    let len = u32::from_le_bytes(get(stream)?) as usize;
    if &magic != WIRE_MAGIC || len > 1 << 17 {
        return Err(bad("not a SearchForm request"));
    }
    let mut v = vec![0u8; len];
    io::Read::read_exact(stream, &mut v)?;
    let request = String::from_utf8(v).map_err(|_| bad("bad volume name"))?;
    let (volume, part) = request.split_once('|').map_or((&request[..], None), |(v, f)| (v, Some(f)));
    let result = if version != WIRE_VERSION {
        Err(format!("service speaks version {WIRE_VERSION}, not {version}"))
    } else if !valid_volume(volume) {
        Err("not a volume".to_string())
    } else if let Some(part) = part {
        folder(volume, part).map_err(|e| e.to_string())
    } else {
        VolumeDevice::open(volume).and_then(|d| read(&d, &|_| {})).map_err(|e| e.to_string())
    };
    let mut w = io::BufWriter::with_capacity(1 << 20, stream);
    match result {
        Ok(scan) => {
            io::Write::write_all(&mut w, &[0])?;
            write_scan(&mut w, &scan)?;
        }
        Err(msg) => {
            io::Write::write_all(&mut w, &[1])?;
            put_u32(&mut w, msg.len() as u32)?;
            io::Write::write_all(&mut w, msg.as_bytes())?;
        }
    }
    io::Write::flush(&mut w)
}

/// Asks the SearchForm service (if installed and running) to read a volume's MFT.
pub fn read_via_service(volume: &str) -> io::Result<Scan> {
    read_via_pipe(PIPE, volume)
}

/// Is the service there to read a drive in seconds?
pub fn service_there() -> bool {
    let p: Vec<u16> = PIPE.encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated pipe name.
    unsafe { windows_sys::Win32::System::Pipes::WaitNamedPipeW(p.as_ptr(), 1000) != 0 }
}

/// Asks the service for what is in a folder this user may not open.
pub fn list_via_service(path: &[u8]) -> io::Result<Listing> {
    let path = std::str::from_utf8(path).map_err(|_| io::ErrorKind::InvalidInput)?;
    // `C:\x`, `\\?\Volume{guid}\x`; a network folder is no volume here.
    let (volume, folder) = path.split_at_checked(if path.starts_with(r"\\?\Volume{") { 49 } else { 2 }).ok_or(io::ErrorKind::InvalidInput)?;
    if !valid_volume(volume) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let s = read_via_pipe(PIPE, &format!("{volume}|{folder}"))?;
    let item = |e: &Entry| Item { name_start: e.name_start, name_len: e.name_len, meta: e.meta, child: NONE, link: e.parent_seq != 0 };
    Ok(Listing { items: s.entries.iter().map(item).collect(), names: s.names })
}

/// Asks the service where on `volume` the folder with this ID is, which this user may not open.
pub fn path_via_service(volume: &str, id: u64) -> io::Result<String> {
    let s = read_via_pipe(PIPE, &format!("{volume}|#{id:x}"))?;
    String::from_utf8(s.names).map_err(|_| bad("bad path"))
}

/// `read_via_service` through the pipe `pipe` (tests run a server of their own).
pub fn read_via_pipe(pipe: &str, volume: &str) -> io::Result<Scan> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_WRITE_DATA, OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT};
    let p: Vec<u16> = pipe.encode_utf16().chain([0]).collect();
    let mut tries = 0;
    let h = loop {
        // What interactive users may do with the service's pipe (not GENERIC_WRITE, which also asks to add instances
        // of it), and whoever answers may know who is asking but not act as them.
        // SAFETY: NUL-terminated pipe name; the handle goes to a File that closes it.
        let h = unsafe {
            CreateFileW(
                p.as_ptr(),
                GENERIC_READ | FILE_WRITE_DATA,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                std::ptr::null_mut(),
            )
        };
        if h != INVALID_HANDLE_VALUE {
            break h;
        }
        let e = io::Error::last_os_error();
        // ERROR_PIPE_BUSY: other volumes' requests took the waiting instances; the service makes a new one for the
        // next client at once, so wait for it (pool members are asked for together).
        tries += 1;
        if e.raw_os_error() != Some(231) || tries > 20 {
            return Err(e);
        }
        // SAFETY: NUL-terminated pipe name.
        unsafe { windows_sys::Win32::System::Pipes::WaitNamedPipeW(p.as_ptr(), 5000) };
    };
    let mut pipe = unsafe { std::fs::File::from_raw_handle(h as _) };
    let mut req = Vec::new();
    req.extend_from_slice(WIRE_MAGIC);
    req.extend_from_slice(&WIRE_VERSION.to_le_bytes());
    req.extend_from_slice(&(volume.len() as u32).to_le_bytes());
    req.extend_from_slice(volume.as_bytes());
    io::Write::write_all(&mut pipe, &req)?;
    let mut r = io::BufReader::with_capacity(1 << 20, pipe);
    let status: [u8; 1] = get(&mut r)?;
    if status[0] != 0 {
        let len = u32::from_le_bytes(get(&mut r)?) as usize;
        let mut m = vec![0u8; len.min(4096)];
        io::Read::read_exact(&mut r, &mut m)?;
        return Err(io::Error::other(format!("the SearchForm service: {}", String::from_utf8_lossy(&m))));
    }
    read_scan(&mut r)
}

#[cfg(test)]
mod wire_tests {
    use super::*;

    #[test]
    fn volumes_the_service_accepts() {
        assert!(valid_volume("C:"));
        assert!(valid_volume(r"\\?\Volume{65846dce-3816-45d7-a044-30ce9bd23c48}\"));
        assert!(!valid_volume(r"\\?\Volume{65846dce-3816-45d7-a044-30ce9bd23c48}\..\x"));
        assert!(!valid_volume(r"C:\Windows"));
        assert!(!valid_volume(r"\\.\PhysicalDrive0"));
        assert!(!valid_volume(r"\\?\Volume{zz846dce-3816-45d7-a044-30ce9bd23c48}\"));
    }

    #[test]
    fn scan_round_trip() {
        let scan = Scan {
            names: b"abcdef".to_vec(),
            entries: vec![Entry { record: 1, parent: 0, parent_seq: 3, name_start: 2, name_len: 3, meta: Meta { size: 9, mtime: 8, ctime: 7, attr: 0x20 } }],
            seq: vec![3, 4],
            records: 2,
        };
        let mut buf = Vec::new();
        write_scan(&mut buf, &scan).unwrap();
        let back = read_scan(&mut &buf[..]).unwrap();
        assert_eq!(back.names, scan.names);
        assert_eq!(back.seq, scan.seq);
        assert_eq!(back.entries.len(), 1);
        assert_eq!(back.name(&back.entries[0]), b"cde");
        assert_eq!(back.entries[0].meta, scan.entries[0].meta);
        // A truncated reply is an error, not a short scan.
        assert!(read_scan(&mut &buf[..buf.len() - 3]).is_err());
    }
}
