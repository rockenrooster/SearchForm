//! The index on disk (`%LOCALAPPDATA%\SearchForm\index.db`), so a start is one read instead of a rescan. The
//! columns are written as they are in memory, behind a header with the roots and their change journals'
//! positions, so the next start catches up on whatever changed while SearchForm wasn't running.
//!
//! Written to a temporary file that then replaces the old one: a crash mid-save leaves the previous index.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;

use std::sync::Arc;

use super::sort::{Order, PRESORTED};
use super::{Bits, Index, NONE, Root, Source, Sorts};

const MAGIC: &[u8; 8] = b"SFINDEX\x01";
/// 2: the presorted orders are saved too (1 had none: they were sorted at every start).
const FORMAT: u32 = 2;
const END: &[u8; 8] = b"SFEND\x00\x00\x01";

fn bytes_of<T: Copy>(v: &[T]) -> &[u8] {
    // SAFETY: plain integer columns; any byte pattern is a valid u8.
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast(), std::mem::size_of_val(v)) }
}

fn read_column<T: Copy + Default>(r: &mut impl Read, n: usize) -> io::Result<Vec<T>> {
    let mut v = vec![T::default(); n];
    // SAFETY: plain integer columns (u32/u64): every byte pattern is a valid value.
    let bytes = unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr().cast::<u8>(), std::mem::size_of_val(&v[..])) };
    r.read_exact(bytes)?;
    Ok(v)
}

fn put_str(w: &mut impl Write, s: &str) -> io::Result<()> {
    w.write_all(&(s.len() as u32).to_le_bytes())?;
    w.write_all(s.as_bytes())
}

fn get_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn get_u64(r: &mut impl Read) -> io::Result<u64> {
    let mut b = [0; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn get_str(r: &mut impl Read) -> io::Result<String> {
    let n = get_u32(r)? as usize;
    if n > 1 << 16 {
        return Err(bad("string too long"));
    }
    let mut b = vec![0; n];
    r.read_exact(&mut b)?;
    String::from_utf8(b).map_err(|_| bad("bad string"))
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("index file: {what}"))
}

pub fn save(idx: &Index, path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("db.tmp");
    {
        let mut w = BufWriter::with_capacity(4 << 20, File::create(&tmp)?);
        w.write_all(MAGIC)?;
        w.write_all(&FORMAT.to_le_bytes())?;
        let n = idx.len();
        w.write_all(&(n as u64).to_le_bytes())?;
        w.write_all(&(idx.names.len() as u64).to_le_bytes())?;
        w.write_all(&(idx.roots.len() as u32).to_le_bytes())?;
        for r in &idx.roots {
            w.write_all(&r.entry.to_le_bytes())?;
            put_str(&mut w, &r.path)?;
            w.write_all(&[r.pool as u8])?;
            w.write_all(&(r.sources.len() as u32).to_le_bytes())?;
            for s in &r.sources {
                put_str(&mut w, &s.volume)?;
                put_str(&mut w, &s.prefix)?;
                w.write_all(&s.journal_id.to_le_bytes())?;
                w.write_all(&s.next_usn.to_le_bytes())?;
            }
        }
        w.write_all(&idx.names)?;
        w.write_all(bytes_of(&idx.parent))?;
        w.write_all(bytes_of(&idx.size))?;
        w.write_all(bytes_of(&idx.mtime))?;
        w.write_all(bytes_of(&idx.ctime))?;
        w.write_all(bytes_of(&idx.attr))?;
        w.write_all(bytes_of(idx.alive.words()))?;
        // Clean orders only (the engine folds them before saving); a missing one is built after loading.
        for key in PRESORTED {
            match idx.sorts.get(key).filter(|o| o.upto as usize == n && !o.stale.any()) {
                Some(o) => {
                    w.write_all(&[1])?;
                    w.write_all(&(o.ids.len() as u64).to_le_bytes())?;
                    w.write_all(bytes_of(&o.ids))?;
                }
                None => w.write_all(&[0])?,
            }
        }
        w.write_all(END)?;
        w.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

pub fn load(path: &Path) -> io::Result<Index> {
    let mut r = BufReader::with_capacity(4 << 20, File::open(path)?);
    let mut magic = [0; 8];
    r.read_exact(&mut magic)?;
    let format = if &magic == MAGIC { get_u32(&mut r)? } else { 0 };
    if !(1..=FORMAT).contains(&format) {
        return Err(bad("not a SearchForm index of this version"));
    }
    let n = get_u64(&mut r)? as usize;
    let names_len = get_u64(&mut r)? as usize;
    if n >= NONE as usize || names_len > u32::MAX as usize {
        return Err(bad("too large"));
    }
    let root_count = get_u32(&mut r)?;
    let mut roots = Vec::new();
    for _ in 0..root_count.min(4096) {
        let entry = get_u32(&mut r)?;
        let path = get_str(&mut r)?;
        let mut pool = [0u8];
        r.read_exact(&mut pool)?;
        let sc = get_u32(&mut r)?;
        let mut sources = Vec::new();
        for _ in 0..sc.min(256) {
            sources.push(Source {
                volume: get_str(&mut r)?,
                prefix: get_str(&mut r)?,
                journal_id: get_u64(&mut r)?,
                next_usn: get_u64(&mut r)? as i64,
            });
        }
        if entry as usize >= n {
            return Err(bad("root out of range"));
        }
        roots.push(Root { entry, path, sources, pool: pool[0] != 0 });
    }
    let names: Vec<u8> = read_column(&mut r, names_len)?;
    let parent: Vec<u32> = read_column(&mut r, n)?;
    let size: Vec<u64> = read_column(&mut r, n)?;
    let mtime: Vec<u64> = read_column(&mut r, n)?;
    let ctime: Vec<u64> = read_column(&mut r, n)?;
    let attr: Vec<u32> = read_column(&mut r, n)?;
    let words: Vec<u64> = read_column(&mut r, n.div_ceil(64))?;
    let mut orders = Vec::new();
    if format >= 2 {
        for key in PRESORTED {
            let mut present = [0u8];
            r.read_exact(&mut present)?;
            if present[0] == 1 {
                let len = get_u64(&mut r)? as usize;
                if len > n {
                    return Err(bad("order too long"));
                }
                let ids: Vec<u32> = read_column(&mut r, len)?;
                if ids.iter().any(|&e| e as usize >= n) {
                    return Err(bad("order out of range"));
                }
                orders.push((key, Order { ids: Arc::new(ids), upto: n as u32, stale: Bits::new(n) }));
            }
        }
    }
    let mut end = [0; 8];
    r.read_exact(&mut end)?;
    if &end != END {
        return Err(bad("truncated"));
    }

    // Name offsets: each name starts after a '\n'.
    if names.first() != Some(&b'\n') || names.last() != Some(&b'\n') {
        return Err(bad("names"));
    }
    let mut name_off = Vec::with_capacity(n);
    name_off.extend(memchr::memchr_iter(b'\n', &names[..names.len() - 1]).map(|p| p as u32 + 1));
    if name_off.len() != n {
        return Err(bad("name count"));
    }
    let mut alive = Bits::new(n);
    alive.words_mut().copy_from_slice(&words);
    alive.resize(n);
    let mut idx = Index {
        names,
        name_off,
        parent,
        first_child: vec![NONE; n],
        next_sibling: vec![NONE; n],
        size,
        mtime,
        ctime,
        attr,
        live: 0,
        alive,
        roots,
        sorts: Sorts::default(),
        changes: 1,
        epoch: 1,
    };
    // Child lists (in id order) and the live count; a parent link that doesn't point backwards is damage.
    for e in (0..n).rev() {
        let p = idx.parent[e];
        if p != NONE && p as usize >= e {
            return Err(bad("parent order"));
        }
        if idx.alive.get(e) {
            idx.live += 1;
            if p != NONE {
                idx.next_sibling[e] = idx.first_child[p as usize];
                idx.first_child[p as usize] = e as u32;
            }
        }
    }
    idx.sorts.install(orders);
    Ok(idx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::tests::*;

    #[test]
    fn round_trip() {
        let mut x = sample();
        x.roots[0].sources.push(Source { volume: r"\\?\Volume{x}\".into(), prefix: String::new(), journal_id: 7, next_usn: 99 });
        let gone = x.lookup(r"C:\Windows\win.ini").unwrap();
        x.kill(gone);
        let path = std::env::temp_dir().join(format!("sf-store-{}.db", std::process::id()));
        save(&x, &path).unwrap();
        let y = load(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(y.len(), x.len());
        assert_eq!(y.live, x.live);
        assert_eq!(y.roots, x.roots);
        assert_eq!(y.names, x.names);
        assert_eq!(y.name_off, x.name_off);
        assert_eq!(y.size, x.size);
        assert!(y.lookup(r"C:\Windows\win.ini").is_none());
        assert_eq!(y.path(y.lookup(r"c:\windows\system32\notepad.exe").unwrap()), r"C:\Windows\System32\notepad.exe");
        let mut kids: Vec<u32> = y.children(y.lookup(r"C:\Windows").unwrap()).collect();
        kids.sort();
        assert_eq!(kids.len(), 1);
    }

    #[test]
    fn orders_survive_saving_and_compaction() {
        use crate::index::sort::{self, SortKey};
        let mut x = sample();
        let gone = x.lookup(r"C:\Windows\win.ini").unwrap();
        x.kill(gone);
        x.sorts.install(sort::build(&x, &sort::PRESORTED));
        let path = std::env::temp_dir().join(format!("sf-store-orders-{}.db", std::process::id()));
        save(&x, &path).unwrap();
        let mut y = load(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        for key in sort::PRESORTED {
            assert_eq!(y.sorts.get(key).unwrap().ids, x.sorts.get(key).unwrap().ids, "{key:?} loaded");
        }
        y.compact();
        let all = Bits::ones(y.len());
        for key in sort::PRESORTED {
            let mut slow: Vec<u32> = all.iter().map(|e| e as u32).collect();
            sort::sort_ids(&y, &mut slow, key);
            assert_eq!(*y.sorts.get(key).expect("kept through compaction").ids, slow, "{key:?} compacted");
        }
        assert_eq!(y.path(y.sorts.get(SortKey::Name).unwrap().ids[0]), r"C:\Users\a.TXT");
    }
}
