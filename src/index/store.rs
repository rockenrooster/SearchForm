//! The index on disk (`%LOCALAPPDATA%\SearchForm\index.db`), so a start is one read instead of a rescan. The
//! columns are written as they are in memory, behind a header with the roots and their change journals'
//! positions, so the next start catches up on whatever changed while SearchForm wasn't running. The names are
//! written front-coded: each as the number of bytes it shares with the name before it, then the rest (a quarter
//! smaller: files in a folder are often numbered or dated).
//!
//! Written to a temporary file that then replaces the old one: a crash mid-save leaves the previous index.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::Arc;

use rayon::prelude::*;

use super::letters::Plain;
use super::sort::{Order, PRESORTED, Packed, SortKey};
use super::{BIG, Bits, Index, NONE, ODD, Root, Source, name_room, room, secs};

const MAGIC: &[u8; 8] = b"SFINDEX\x01";
/// 2: the presorted orders are saved too (1 had none: they were sorted at every start).
/// 3: narrow columns, front-coded names and packed orders (older ones are converted when loaded).
/// 4: the same, kept by a version that misses nothing it knows of. Those before 0.1.0.3 could miss changes for good, so
/// an index of theirs is used as it is while every drive is read once more.
const FORMAT: u32 = 4;
const END: &[u8; 8] = b"SFEND\x00\x00\x01";
/// Names per block of the front-coded names: each is decoded on its own, so a load decodes them in parallel.
const BLOCK: usize = 1 << 12;

fn bytes_of<T: Copy>(v: &[T]) -> &[u8] {
    // SAFETY: plain integer columns; any byte pattern is a valid u8.
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast(), std::mem::size_of_val(v)) }
}

/// `n` values, with room for `spare` more (untouched pages: nothing is read or written there).
fn read_column<T: Copy + Default>(r: &mut impl Read, n: usize, spare: usize) -> io::Result<Vec<T>> {
    let mut v = vec![T::default(); n + spare];
    // SAFETY: plain integer columns (u8/u32/u64): every byte pattern is a valid value, and `n` of them fit.
    let bytes = unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr().cast::<u8>(), n * std::mem::size_of::<T>()) };
    r.read_exact(bytes)?;
    v.truncate(n);
    Ok(v)
}

fn none_column(n: usize) -> Vec<u32> {
    let mut v = vec![NONE; n + room(n)];
    v.truncate(n);
    v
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

fn get_bool(r: &mut impl Read) -> io::Result<bool> {
    let mut b = [0];
    r.read_exact(&mut b)?;
    Ok(b[0] != 0)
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

fn write_header(w: &mut impl Write, idx: &Index, format: u32) -> io::Result<()> {
    w.write_all(MAGIC)?;
    w.write_all(&format.to_le_bytes())?;
    w.write_all(&(idx.len() as u64).to_le_bytes())?;
    w.write_all(&(idx.names.len() as u64).to_le_bytes())?;
    w.write_all(&(idx.roots.len() as u32).to_le_bytes())?;
    for r in &idx.roots {
        w.write_all(&r.entry.to_le_bytes())?;
        put_str(w, &r.path)?;
        w.write_all(&[r.pool as u8])?;
        w.write_all(&(r.sources.len() as u32).to_le_bytes())?;
        for s in &r.sources {
            put_str(w, &s.volume)?;
            put_str(w, &s.prefix)?;
            w.write_all(&s.journal_id.to_le_bytes())?;
            w.write_all(&s.next_usn.to_le_bytes())?;
        }
    }
    Ok(())
}

pub fn save(idx: &Index, path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("db.tmp");
    {
        let mut w = BufWriter::with_capacity(4 << 20, File::create(&tmp)?);
        let n = idx.len();
        write_header(&mut w, idx, FORMAT)?;
        write_names(&mut w, &idx.names)?;
        w.write_all(bytes_of(&idx.parent))?;
        w.write_all(bytes_of(&idx.sizes))?;
        write_pairs(&mut w, idx.big.iter().map(|(&e, &v)| (e, v)))?;
        w.write_all(bytes_of(&idx.mtime))?;
        w.write_all(bytes_of(&idx.ctime))?;
        w.write_all(&(idx.attr_sets.len() as u32).to_le_bytes())?;
        w.write_all(bytes_of(&idx.attr_sets))?;
        w.write_all(&idx.attr_ix)?;
        write_pairs(&mut w, idx.attr_odd.iter().map(|(&e, &v)| (e, v as u64)))?;
        w.write_all(bytes_of(idx.alive.words()))?;
        // Clean orders only (the engine folds them before saving); a missing one is built after loading.
        for key in PRESORTED {
            match idx.sorts.get(key).filter(|o| o.upto as usize == n && !o.stale.any()) {
                Some(o) => {
                    let (bytes, wide) = o.ids.as_bytes();
                    w.write_all(&[1, wide as u8])?;
                    w.write_all(&(o.ids.len() as u64).to_le_bytes())?;
                    w.write_all(bytes)?;
                }
                None => w.write_all(&[0])?,
            }
        }
        w.write_all(END)?;
        w.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

/// Entry and value pairs, by entry (the few sizes and attributes kept outside their columns).
fn write_pairs(w: &mut impl Write, pairs: impl Iterator<Item = (u32, u64)>) -> io::Result<()> {
    let mut v: Vec<(u32, u64)> = pairs.collect();
    v.sort_unstable();
    w.write_all(&(v.len() as u32).to_le_bytes())?;
    for (e, x) in v {
        w.write_all(&e.to_le_bytes())?;
        w.write_all(&x.to_le_bytes())?;
    }
    Ok(())
}

fn read_pairs(r: &mut impl Read, n: usize) -> io::Result<Vec<(u32, u64)>> {
    let len = get_u32(r)?;
    if len as usize > n {
        return Err(bad("too many values"));
    }
    let mut v = Vec::with_capacity(len as usize);
    for _ in 0..len {
        let e = get_u32(r)?;
        if e as usize >= n {
            return Err(bad("value out of range"));
        }
        v.push((e, get_u64(r)?));
    }
    Ok(v)
}

/// `\n` name `\n` name ... `\n` front-coded: where each block's rests and names start, each name's count of bytes
/// shared with the one before it (up to 255; 0 at the start of a block), then the rests, each with its `\n`.
fn write_names(w: &mut impl Write, names: &[u8]) -> io::Result<()> {
    let each = || names[1..].split_inclusive(|&b| b == b'\n');
    let (mut table, mut shared): (Vec<u64>, Vec<u8>) = Default::default();
    let (mut rests, mut at, mut prev) = (0, 1, &b""[..]);
    for (i, name) in each().enumerate() {
        if i % BLOCK == 0 {
            table.extend([rests, at]);
            prev = b"";
        }
        let k = prev.iter().zip(&name[..name.len() - 1]).take(255).take_while(|(a, b)| a == b).count();
        shared.push(k as u8);
        rests += (name.len() - k) as u64;
        at += name.len() as u64;
        prev = &name[..name.len() - 1];
    }
    w.write_all(&rests.to_le_bytes())?;
    w.write_all(bytes_of(&table))?;
    w.write_all(&shared)?;
    for (name, &k) in each().zip(&shared) {
        w.write_all(&name[k as usize..])?;
    }
    Ok(())
}

/// Undoes [`write_names`]; also returns where each name starts, and the names with letters that count as others.
/// `size`: the file's length.
fn read_names(r: &mut impl Read, n: usize, len: usize, size: u64) -> io::Result<(Vec<u8>, Vec<u32>, Plain)> {
    let rests = get_u64(r)? as usize;
    let mut table: Vec<u64> = read_column(r, 2 * n.div_ceil(BLOCK), 2)?;
    table.extend([rests as u64, len as u64]);
    let shared: Vec<u8> = read_column(r, n, 0)?;
    let total = shared.iter().map(|&k| k as u64).sum::<u64>() + 1 + rests as u64;
    let ordered = |i: usize| table.iter().skip(i).step_by(2).is_sorted();
    if rests as u64 > size || total != len as u64 || table[..2] != [0, 1] && n > 0 || !ordered(0) || !ordered(1) {
        return Err(bad("names"));
    }
    let mut from = vec![0u8; rests];
    r.read_exact(&mut from)?;
    let mut names = vec![0u8; len + name_room(len)];
    names[0] = b'\n';
    let mut starts = vec![0u32; n + room(n)];
    // Each block's rests and counts, and the parts of `names` and `starts` it fills.
    let mut blocks = Vec::with_capacity(table.len() / 2);
    let mut spare = &mut names[1..len];
    for ((t, counts), starts) in table.windows(4).step_by(2).zip(shared.chunks(BLOCK)).zip(starts[..n].chunks_mut(BLOCK)) {
        let (out, rest) = spare.split_at_mut((t[3] - t[1]) as usize);
        blocks.push((&from[t[0] as usize..t[2] as usize], counts, t[1] as usize, out, starts));
        spare = rest;
    }
    let found: Option<Vec<Plain>> = blocks
        .into_par_iter()
        .enumerate()
        .map(|(i, (from, counts, base, out, starts))| unpack(from, counts, base, out, starts).then(|| Plain::find((i * BLOCK) as u32, out)))
        .collect();
    let mut plain = Plain::default();
    found.ok_or_else(|| bad("names"))?.into_iter().for_each(|p| plain.append(&p, 0));
    names.truncate(len);
    starts.truncate(n);
    Ok((names, starts, plain))
}

/// One block's names into `out` (which starts at `base` in the names buffer); false if it is damaged.
fn unpack(mut from: &[u8], counts: &[u8], base: usize, out: &mut [u8], starts: &mut [u32]) -> bool {
    let (mut at, mut prev, mut prev_len) = (0, 0, 0);
    for (&k, start) in counts.iter().zip(starts) {
        let k = k as usize;
        let Some(i) = memchr::memchr(b'\n', from) else { return false };
        let end = at + k + i + 1;
        if k > prev_len || end > out.len() {
            return false;
        }
        *start = (base + at) as u32;
        out.copy_within(prev..prev + k, at);
        out[at + k..end].copy_from_slice(&from[..=i]);
        (prev, prev_len, at) = (at, k + i, end);
        from = &from[i + 1..];
    }
    at == out.len() && from.is_empty()
}

pub fn load(path: &Path) -> io::Result<Index> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    read(&mut BufReader::with_capacity(4 << 20, file), size)
}

fn read(r: &mut impl Read, size: u64) -> io::Result<Index> {
    let mut magic = [0; 8];
    r.read_exact(&mut magic)?;
    let format = if &magic == MAGIC { get_u32(r)? } else { 0 };
    if !(1..=FORMAT).contains(&format) {
        return Err(bad("not a SearchForm index of this version"));
    }
    let n = get_u64(r)? as usize;
    let names_len = get_u64(r)? as usize;
    // (An entry takes 18 bytes or more, and the names before format 3 were as long as in memory.)
    if n >= NONE as usize || n as u64 > size / 16 || names_len > u32::MAX as usize || (format < 3 && names_len as u64 > size) {
        return Err(bad("too large"));
    }
    let root_count = get_u32(r)?;
    let mut roots = Vec::new();
    for _ in 0..root_count.min(4096) {
        let entry = get_u32(r)?;
        let path = get_str(r)?;
        let mut pool = [0u8];
        r.read_exact(&mut pool)?;
        let sc = get_u32(r)?;
        let mut sources = Vec::new();
        for _ in 0..sc.min(256) {
            sources.push(Source {
                volume: get_str(r)?,
                prefix: get_str(r)?,
                journal_id: get_u64(r)?,
                next_usn: get_u64(r)? as i64,
            });
        }
        if entry as usize >= n {
            return Err(bad("root out of range"));
        }
        if format < 4 {
            sources.clear(); // without its journals' positions a root is read again (`engine::start_plans`)
        }
        roots.push(Root { entry, path, sources, pool: pool[0] != 0 });
    }
    let mut idx = Index { roots, changes: 1, epoch: 1, ..Default::default() };
    if format >= 3 {
        (idx.names, idx.name_off, idx.plain) = read_names(r, n, names_len, size)?;
        idx.parent = read_column(r, n, room(n))?;
        idx.sizes = read_column(r, n, room(n))?;
        idx.big = read_pairs(r, n)?.into_iter().collect();
        idx.mtime = read_column(r, n, room(n))?;
        idx.ctime = read_column(r, n, room(n))?;
        let sets = get_u32(r)? as usize;
        if sets > ODD as usize {
            return Err(bad("attributes"));
        }
        idx.attr_sets = read_column(r, sets, 0)?;
        idx.attr_find = idx.attr_sets.iter().enumerate().map(|(i, &a)| (a, i as u8)).collect();
        idx.attr_ix = read_column(r, n, room(n))?;
        idx.attr_odd = read_pairs(r, n)?.into_iter().map(|(e, a)| (e, a as u32)).collect();
        let odd = idx.attr_ix.iter().filter(|&&i| i == ODD).count();
        let big = idx.sizes.iter().filter(|&&s| s == BIG).count();
        if idx.attr_ix.iter().any(|&i| i != ODD && i as usize >= sets) || odd != idx.attr_odd.len() || big != idx.big.len() {
            return Err(bad("sizes or attributes"));
        }
    } else {
        // Before format 3: 8-byte sizes and dates, 4-byte attributes, plain names and orders.
        idx.names = read_column(r, names_len, name_room(names_len))?;
        idx.parent = read_column(r, n, room(n))?;
        let size: Vec<u64> = read_column(r, n, 0)?;
        idx.sizes = Vec::with_capacity(n + room(n));
        idx.sizes.resize(n, 0);
        size.into_iter().enumerate().filter(|&(_, s)| s != 0).for_each(|(e, s)| idx.set_size(e as u32, s));
        for times in [&mut idx.mtime, &mut idx.ctime] {
            let t: Vec<u64> = read_column(r, n, 0)?;
            *times = Vec::with_capacity(n + room(n));
            times.extend(t.into_iter().map(secs));
        }
        let attr: Vec<u32> = read_column(r, n, 0)?;
        idx.attr_ix = Vec::with_capacity(n + room(n));
        idx.attr_ix.resize(n, 0);
        attr.into_iter().enumerate().for_each(|(e, a)| idx.set_attr(e as u32, a));
    }
    let words: Vec<u64> = read_column(r, n.div_ceil(64), 0)?;
    let mut orders = Vec::new();
    if format >= 2 {
        for key in PRESORTED {
            let mut present = [0u8];
            r.read_exact(&mut present)?;
            if present[0] == 1 {
                let wide = if format >= 3 { get_bool(r)? } else { true };
                let len = get_u64(r)? as usize;
                if len > n {
                    return Err(bad("order too long"));
                }
                let ids = if format >= 3 {
                    Packed::read(r, len, wide)?
                } else {
                    let ids: Vec<u32> = read_column(r, len, 0)?;
                    Packed::new(ids.into_iter(), n)
                };
                // (A Path order from before format 3 may have the drives in the order they were read: built anew.)
                if format >= 3 || key != SortKey::Path {
                    orders.push((key, Order { ids: Arc::new(ids), upto: n as u32, stale: Bits::new(n) }));
                }
            }
        }
    }
    if orders.par_iter().any(|(_, o)| o.ids.max().is_some_and(|e| e as usize >= n)) {
        return Err(bad("order out of range"));
    }
    let mut end = [0; 8];
    r.read_exact(&mut end)?;
    if &end != END {
        return Err(bad("truncated"));
    }

    // Name offsets: each name starts after a '\n'.
    if format < 3 {
        let names = &idx.names;
        if names.first() != Some(&b'\n') || names.last() != Some(&b'\n') {
            return Err(bad("names"));
        }
        idx.name_off = Vec::with_capacity(n + room(n));
        idx.name_off.extend(memchr::memchr_iter(b'\n', &names[..names.len() - 1]).map(|p| p as u32 + 1));
        if idx.name_off.len() != n {
            return Err(bad("name count"));
        }
        idx.plain = Plain::find(0, &idx.names[1..]);
    }
    idx.alive = Bits::new(n);
    idx.alive.words_mut().copy_from_slice(&words);
    idx.alive.resize(n);
    idx.first_child = none_column(n);
    idx.next_sibling = none_column(n);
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
    use crate::index::Meta;
    use crate::index::tests::*;

    #[test]
    fn round_trip() {
        let mut x = sample();
        x.roots[0].sources.push(Source { volume: r"\\?\Volume{x}\".into(), prefix: String::new(), journal_id: 7, next_usn: 99 });
        let gone = x.lookup(r"C:\Windows\win.ini").unwrap();
        x.kill(gone);
        let music = x.lookup(r"D:\Music").unwrap();
        x.push(music, b"song (live).wav", Meta { size: 5 << 30, attr: 0x2020, ..meta_file(0, 1_700_000_000) });
        let cafe = x.push(music, "caf\u{e9}.mp3".as_bytes(), meta_file(1, 1));
        let path = std::env::temp_dir().join(format!("sf-store-{}.db", std::process::id()));
        save(&x, &path).unwrap();
        let y = load(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(y.len(), x.len());
        assert_eq!(y.live, x.live);
        assert_eq!(y.roots, x.roots);
        assert_eq!(y.names, x.names);
        assert_eq!(y.name_off, x.name_off);
        assert_eq!(y.plain.of(cafe), Some(&b"\ncafe.mp3\n"[..]));
        assert_same(&y, &x);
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
            assert_eq!(y.sorts.get(key).expect("kept through compaction").ids.iter().collect::<Vec<_>>(), slow, "{key:?} compacted");
        }
        assert_eq!(y.path(y.sorts.get(SortKey::Name).unwrap().ids.get(0)), r"C:\Users\a.TXT");
    }

    fn temp(what: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("sf-store-{what}-{}.db", std::process::id()))
    }

    fn assert_same(y: &Index, x: &Index) {
        assert_eq!(y.len(), x.len());
        for e in 0..x.len() as u32 {
            assert_eq!((y.path(e), y.meta(e), y.is_alive(e)), (x.path(e), x.meta(e), x.is_alive(e)));
        }
        assert_eq!((&y.big, &y.attr_odd), (&x.big, &x.attr_odd));
    }

    /// The file versions up to 0.1.0.1 wrote: an update must not throw the index away.
    #[test]
    fn the_previous_format_is_converted() {
        let mut x = sample();
        x.roots[0].sources.push(Source { volume: r"\\?\Volume{x}\".into(), prefix: String::new(), journal_id: 7, next_usn: 99 });
        let music = x.lookup(r"D:\Music").unwrap();
        x.push(music, b"album.iso", Meta { size: 6 << 30, attr: 0x21, ..meta_file(0, 1_700_000_000) });
        x.sorts.install(crate::index::sort::build(&x, &PRESORTED));
        let n = x.len() as u32;
        let mut w = Vec::new();
        write_header(&mut w, &x, 2).unwrap();
        w.extend_from_slice(&x.names);
        w.extend_from_slice(bytes_of(&x.parent));
        for col in [|m: Meta| m.size, |m: Meta| m.mtime, |m: Meta| m.ctime] {
            w.extend_from_slice(bytes_of(&(0..n).map(|e| col(x.meta(e))).collect::<Vec<u64>>()));
        }
        w.extend_from_slice(bytes_of(&(0..n).map(|e| x.attr(e)).collect::<Vec<u32>>()));
        w.extend_from_slice(bytes_of(x.alive.words()));
        for key in PRESORTED {
            let ids: Vec<u32> = x.sorts.get(key).unwrap().ids.iter().collect();
            w.push(1);
            w.extend_from_slice(&(ids.len() as u64).to_le_bytes());
            w.extend_from_slice(bytes_of(&ids));
        }
        w.extend_from_slice(END);
        let path = temp("v2");
        std::fs::write(&path, w).unwrap();
        let y = load(&path);
        let _ = std::fs::remove_file(&path);
        let y = y.unwrap();
        assert_same(&y, &x);
        assert!(y.roots[0].sources.is_empty(), "read once more");
        assert_eq!(y.size(0), x.size(0));
        for key in [SortKey::Name, SortKey::Size, SortKey::Mtime] {
            assert_eq!(y.sorts.get(key).unwrap().ids, x.sorts.get(key).unwrap().ids, "{key:?}");
        }
        assert!(y.sorts.get(SortKey::Path).is_none(), "built anew");
    }

    #[test]
    fn names_round_trip_front_coded() {
        let long = "x".repeat(300);
        let mut list: Vec<String> = ["IMG_0001.JPG", "IMG_0002.JPG", "IMG_0002.JPG", "IMG", "", "i", "\u{e9}t\u{e9}"].map(String::from).to_vec();
        list.extend([format!("{long}a"), format!("{long}b"), long.clone()]);
        // Over several blocks, the first name of each shares nothing.
        let many: Vec<String> = (0..2 * BLOCK + 10).map(|i| format!("File {:05}.txt", i / 3)).collect();
        for names in [list, many, Vec::new()] {
            let mut raw = vec![b'\n'];
            names.iter().for_each(|n| {
                raw.extend_from_slice(n.as_bytes());
                raw.push(b'\n');
            });
            let mut w = Vec::new();
            write_names(&mut w, &raw).unwrap();
            let (back, starts, plain) = read_names(&mut w.as_slice(), names.len(), raw.len(), w.len() as u64).unwrap();
            assert_eq!(back, raw);
            assert_eq!(plain.ids().iter().map(|&e| names[e as usize].as_str()).collect::<Vec<_>>(), names.iter().filter(|n| !n.is_ascii()).collect::<Vec<_>>());
            let mut at = 1;
            for (name, &start) in names.iter().zip(&starts) {
                assert_eq!(start, at);
                at += name.len() as u32 + 1;
            }
            // Damage is an error or other names, never a panic.
            for i in (0..w.len()).filter(|_| names.len() < 100) {
                for v in [0, 1, b'\n', 255] {
                    let mut bad = w.clone();
                    bad[i] = v;
                    let _ = read_names(&mut bad.as_slice(), names.len(), raw.len(), w.len() as u64);
                }
            }
        }
    }

    #[test]
    fn a_damaged_file_is_an_error() {
        let mut x = sample();
        x.sorts.install(crate::index::sort::build(&x, &PRESORTED));
        let path = temp("damaged");
        save(&x, &path).unwrap();
        let good = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        for i in 0..good.len() {
            for v in [0, 7, 255] {
                let mut bad = good.clone();
                bad[i] = v;
                if let Ok(y) = read(&mut bad.as_slice(), bad.len() as u64) {
                    // Whatever still loads can be searched and shown.
                    for e in 0..y.len() as u32 {
                        let _ = (y.path(e), y.meta(e));
                    }
                }
            }
            assert!(read(&mut &good[..i], i as u64).is_err(), "cut at {i}");
        }
    }
}
