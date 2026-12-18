//! Result order. Sorting millions of results per keystroke would cost more than finding them, so the index keeps
//! presorted orders (name, path, size, date modified) and a result is the order filtered by its hits.
//!
//! An order covers the entries that existed when it was built (`upto`). Entries added since, and entries whose
//! size or date changed since (`stale`), are sorted per query and merged in, until a rebuild in the background
//! takes them in.

use std::cmp::Ordering;
use std::mem::MaybeUninit;
use std::sync::Arc;

use rayon::prelude::*;

use super::{Bits, Index, cmp_name};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum SortKey {
    Name,
    Path,
    Size,
    Ext,
    Mtime,
    Ctime,
    Attr,
}

impl SortKey {
    pub const ALL: [SortKey; 7] = [SortKey::Name, SortKey::Path, SortKey::Size, SortKey::Ext, SortKey::Mtime, SortKey::Ctime, SortKey::Attr];

    pub fn label(self) -> &'static str {
        match self {
            SortKey::Name => "Name",
            SortKey::Path => "Path",
            SortKey::Size => "Size",
            SortKey::Ext => "Extension",
            SortKey::Mtime => "Date Modified",
            SortKey::Ctime => "Date Created",
            SortKey::Attr => "Attributes",
        }
    }

    pub fn parse(s: &str) -> Option<SortKey> {
        SortKey::ALL.into_iter().find(|k| k.label().eq_ignore_ascii_case(s.trim()))
    }

    /// Big first on the first click (sizes and dates), as in Explorer.
    pub fn descending_first(self) -> bool {
        matches!(self, SortKey::Size | SortKey::Mtime | SortKey::Ctime)
    }
}

#[derive(Default, Clone)]
pub struct Order {
    /// Shared with results that are the whole order (an empty search hands it out without copying).
    pub ids: Arc<Vec<u32>>,
    pub upto: u32,
    pub stale: Bits,
}

impl Order {
    fn touch(&mut self, e: usize) {
        if e < self.upto as usize {
            self.stale.set(e);
        }
    }
}

#[derive(Default, Clone)]
pub struct Sorts {
    pub name: Order,
    pub path: Order,
    pub size: Order,
    pub mtime: Order,
}

impl Sorts {
    /// After `compact`: entries are in path order already; the other orders are built later.
    pub fn path_ordered(n: usize) -> Sorts {
        Sorts {
            path: Order { ids: Arc::new((0..n as u32).collect()), upto: n as u32, stale: Bits::new(n) },
            ..Default::default()
        }
    }

    pub fn touch_size(&mut self, e: usize) {
        self.size.touch(e);
    }

    pub fn touch_mtime(&mut self, e: usize) {
        self.mtime.touch(e);
    }

    pub fn get(&self, key: SortKey) -> Option<&Order> {
        let o = match key {
            SortKey::Name => &self.name,
            SortKey::Path => &self.path,
            SortKey::Size => &self.size,
            SortKey::Mtime => &self.mtime,
            _ => return None,
        };
        (o.upto > 0).then_some(o)
    }

    fn slot(&mut self, key: SortKey) -> Option<&mut Order> {
        match key {
            SortKey::Name => Some(&mut self.name),
            SortKey::Path => Some(&mut self.path),
            SortKey::Size => Some(&mut self.size),
            SortKey::Mtime => Some(&mut self.mtime),
            _ => None,
        }
    }

    /// How many entries a query sorts by itself for this order (new plus stale); 0 when the order is clean.
    pub fn backlog_of(&self, key: SortKey, n: usize) -> usize {
        self.get(key).map_or(0, |o| n - (o.upto as usize).min(n) + o.stale.count())
    }

    /// Puts orders built by [`build`] or [`fold`] in place. Only the updater changes the index, and it builds
    /// and installs in turn, so nothing can have gone stale in between.
    pub fn install(&mut self, built: Vec<(SortKey, Order)>) {
        for (key, order) in built {
            if let Some(slot) = self.slot(key) {
                *slot = order;
            }
        }
    }
}

/// The keys with a presorted order.
pub const PRESORTED: [SortKey; 4] = [SortKey::Name, SortKey::Path, SortKey::Size, SortKey::Mtime];

/// Builds the orders for `idx` as it is now (no lock is needed beyond reading `idx`).
pub fn build(idx: &Index, keys: &[SortKey]) -> Vec<(SortKey, Order)> {
    let n = idx.len();
    keys.iter()
        .map(|&key| {
            let ids = if key == SortKey::Path {
                path_order(idx)
            } else {
                let mut ids: Vec<u32> = idx.alive.iter().map(|e| e as u32).collect();
                sort_ids(idx, &mut ids, key);
                ids
            };
            (key, Order { ids: Arc::new(ids), upto: n as u32, stale: Bits::new(n) })
        })
        .collect()
}

/// The order with everything that changed since folded in (new entries placed, changed ones moved, deleted ones
/// dropped): one pass over the order instead of a full sort. None if `key` has no order yet.
pub fn fold(idx: &Index, key: SortKey) -> Option<Order> {
    let order = idx.sorts.get(key)?;
    let n = idx.len();
    let upto = order.upto as usize;
    let main = par_filter(&order.ids, |e| idx.alive.get(e as usize) && !order.stale.get(e as usize));
    let mut extra: Vec<u32> = order.stale.iter().filter(|&e| idx.alive.get(e)).map(|e| e as u32).collect();
    extra.extend((upto..n).filter(|&e| idx.alive.get(e)).map(|e| e as u32));
    let ids = if extra.is_empty() {
        main
    } else {
        sort_ids(idx, &mut extra, key);
        merge(idx, key, &main, &extra)
    };
    Some(Order { ids: Arc::new(ids), upto: n as u32, stale: Bits::new(n) })
}

/// Every live entry, depth first, each folder's children by name.
fn path_order(idx: &Index) -> Vec<u32> {
    let mut out = Vec::with_capacity(idx.live);
    let mut roots: Vec<u32> = idx.roots.iter().map(|r| r.entry).filter(|&e| idx.is_alive(e)).collect();
    roots.sort_unstable_by(|&a, &b| cmp_name(idx.name(a), idx.name(b)));
    let mut stack: Vec<u32> = roots.into_iter().rev().collect();
    let mut kids = Vec::new();
    while let Some(e) = stack.pop() {
        out.push(e);
        kids.clear();
        kids.extend(idx.children(e));
        kids.sort_unstable_by(|&a, &b| cmp_name(idx.name(b), idx.name(a)));
        stack.extend_from_slice(&kids);
    }
    out
}

/// Extension (after the last dot), lowercase-compared; folders have none.
pub fn ext_of(name: &[u8]) -> &[u8] {
    match memchr::memrchr(b'.', name) {
        Some(i) if i > 0 => &name[i + 1..],
        _ => b"",
    }
}

/// `C:\a b` vs `C:\a\b`: comparing paths a component at a time is comparing bytes with `\` lowest.
fn path_key(idx: &Index, e: u32, out: &mut Vec<u8>) {
    out.clear();
    idx.path_into(e, out);
    for b in out.iter_mut() {
        *b = if *b == b'\\' { 1 } else { b.to_ascii_lowercase() };
    }
}

fn cmp_by(idx: &Index, key: SortKey, a: u32, b: u32) -> Ordering {
    let (i, j) = (a as usize, b as usize);
    let tie = || a.cmp(&b);
    match key {
        SortKey::Name => cmp_name(idx.name(a), idx.name(b)).then_with(tie),
        SortKey::Size => idx.size[i].cmp(&idx.size[j]).then_with(tie),
        SortKey::Mtime => idx.mtime[i].cmp(&idx.mtime[j]).then_with(tie),
        SortKey::Ctime => idx.ctime[i].cmp(&idx.ctime[j]).then_with(tie),
        SortKey::Attr => idx.attr[i].cmp(&idx.attr[j]).then_with(tie),
        SortKey::Ext => {
            let (na, nb) = (idx.name(a), idx.name(b));
            let ea = if idx.is_dir(a) { &b""[..] } else { ext_of(na) };
            let eb = if idx.is_dir(b) { &b""[..] } else { ext_of(nb) };
            cmp_name(ea, eb).then_with(|| cmp_name(na, nb)).then_with(tie)
        }
        SortKey::Path => {
            let (mut ka, mut kb) = (Vec::new(), Vec::new());
            path_key(idx, a, &mut ka);
            path_key(idx, b, &mut kb);
            ka.cmp(&kb).then_with(tie)
        }
    }
}

/// After renumbering (compaction), entries with equal keys must be in id order again (ties go by id): sorts each
/// run of equal keys by id, leaving the rest as it is.
pub fn fix_ties(idx: &Index, ids: &mut [u32], key: SortKey) {
    let same = |a: u32, b: u32| match key {
        SortKey::Name => idx.name(a) == idx.name(b),
        SortKey::Size => idx.size[a as usize] == idx.size[b as usize],
        SortKey::Mtime => idx.mtime[a as usize] == idx.mtime[b as usize],
        SortKey::Ctime => idx.ctime[a as usize] == idx.ctime[b as usize],
        SortKey::Attr => idx.attr[a as usize] == idx.attr[b as usize],
        SortKey::Path | SortKey::Ext => false,
    };
    let mut i = 0;
    while i < ids.len() {
        let mut j = i + 1;
        while j < ids.len() && same(ids[i], ids[j]) {
            j += 1;
        }
        if j - i > 1 {
            ids[i..j].sort_unstable();
        }
        i = j;
    }
}

/// Sorts entry ids by `key` (ascending), in parallel.
pub fn sort_ids(idx: &Index, ids: &mut [u32], key: SortKey) {
    match key {
        SortKey::Size => ids.par_sort_unstable_by_key(|&e| (idx.size[e as usize], e)),
        SortKey::Mtime => ids.par_sort_unstable_by_key(|&e| (idx.mtime[e as usize], e)),
        SortKey::Ctime => ids.par_sort_unstable_by_key(|&e| (idx.ctime[e as usize], e)),
        SortKey::Attr => ids.par_sort_unstable_by_key(|&e| (idx.attr[e as usize], e)),
        SortKey::Name => {
            // An 8-byte lowercase prefix settles most comparisons without touching the names again.
            let mut keyed: Vec<(u64, u32)> = ids.par_iter().map(|&e| (prefix_key(idx.name(e)), e)).collect();
            keyed.par_sort_unstable_by(|x, y| {
                x.0.cmp(&y.0).then_with(|| cmp_name(idx.name(x.1), idx.name(y.1))).then_with(|| x.1.cmp(&y.1))
            });
            for (d, (_, e)) in ids.iter_mut().zip(keyed) {
                *d = e;
            }
        }
        SortKey::Path => {
            let mut keyed: Vec<(Vec<u8>, u32)> = ids
                .par_iter()
                .map(|&e| {
                    let mut k = Vec::new();
                    path_key(idx, e, &mut k);
                    (k, e)
                })
                .collect();
            keyed.par_sort_unstable();
            for (d, (_, e)) in ids.iter_mut().zip(keyed) {
                *d = e;
            }
        }
        SortKey::Ext => ids.par_sort_unstable_by(|&a, &b| cmp_by(idx, key, a, b)),
    }
}

fn prefix_key(name: &[u8]) -> u64 {
    let mut k = [0u8; 8];
    for (d, s) in k.iter_mut().zip(name) {
        *d = s.to_ascii_lowercase();
    }
    u64::from_be_bytes(k)
}

/// Result ids in order: possibly the index's own presorted order (shared, not copied), read backwards for a
/// descending sort.
#[derive(Clone, Default)]
pub struct Ids {
    v: Arc<Vec<u32>>,
    rev: bool,
    /// In index order, not sorted yet (see [`ordered_for_search`]).
    unsorted: bool,
}

impl Ids {
    pub fn unsorted(&self) -> bool {
        self.unsorted
    }

    pub fn len(&self) -> usize {
        self.v.len()
    }

    pub fn is_empty(&self) -> bool {
        self.v.is_empty()
    }

    #[inline]
    pub fn get(&self, row: usize) -> Option<u32> {
        let n = self.v.len();
        (row < n).then(|| if self.rev { self.v[n - 1 - row] } else { self.v[row] })
    }

    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.len()).map(|i| self.get(i).unwrap())
    }

    pub fn to_vec(&self) -> Vec<u32> {
        self.iter().collect()
    }
}

/// Keeps the ids of `src` that pass `keep`, in order, in parallel: count per chunk, then each chunk writes its
/// own slice of the result (no joining copy).
fn par_filter(src: &[u32], keep: impl Fn(u32) -> bool + Sync) -> Vec<u32> {
    const PART: usize = 1 << 16;
    let counts: Vec<usize> = src.par_chunks(PART).map(|c| c.iter().filter(|&&e| keep(e)).count()).collect();
    let total: usize = counts.iter().sum();
    let mut out: Vec<u32> = Vec::with_capacity(total);
    {
        let mut spare: &mut [MaybeUninit<u32>] = &mut out.spare_capacity_mut()[..total];
        let mut slots = Vec::with_capacity(counts.len());
        for &c in &counts {
            let (head, tail) = spare.split_at_mut(c);
            slots.push(head);
            spare = tail;
        }
        src.par_chunks(PART).zip(slots).for_each(|(chunk, slot)| {
            let mut i = 0;
            for &e in chunk {
                if keep(e) {
                    slot[i].write(e);
                    i += 1;
                }
            }
        });
    }
    // SAFETY: every slot was written: each chunk wrote exactly as many ids as it counted.
    unsafe { out.set_len(total) };
    out
}

/// The hits in `key` order (`desc` reads it backwards).
pub fn ordered(idx: &Index, hits: &Bits, key: SortKey, desc: bool) -> Ids {
    order_hits(idx, hits, key, desc, usize::MAX)
}

/// [`ordered`] for a search. When a presorted order is missing or far behind (a drive was just indexed and its order
/// is being built on two background threads) and over a million hits would have to be sorted here, they come in
/// index order instead, marked unsorted: sorting millions on every search would starve that build. The window
/// searches again until the order is in.
pub fn ordered_for_search(idx: &Index, hits: &Bits, key: SortKey, desc: bool) -> Ids {
    order_hits(idx, hits, key, desc, 1 << 20)
}

/// `ordered`, sorting at most `limit` hits here when `key` is presorted.
fn order_hits(idx: &Index, hits: &Bits, key: SortKey, desc: bool, limit: usize) -> Ids {
    let n = idx.len();
    let k = hits.count();
    let later = || Ids { v: Arc::new(hits.iter().map(|e| e as u32).collect()), rev: desc, unsorted: true };
    let v = match idx.sorts.get(key) {
        Some(order) if k > 4096 + n / 256 => {
            let upto = order.upto as usize;
            let clean = upto == n && !order.stale.any();
            if clean && k == order.ids.len() && k == idx.live {
                // Everything there is (an empty search): the order itself.
                return Ids { v: order.ids.clone(), rev: desc, unsorted: false };
            }
            // New and stale hits: sorted here and merged in.
            let mut extra: Vec<u32> = order.stale.iter().filter(|&e| hits.get(e)).map(|e| e as u32).collect();
            extra.extend((upto..n).filter(|&e| hits.get(e)).map(|e| e as u32));
            if extra.len() > limit {
                return later();
            }
            let main = if clean {
                par_filter(&order.ids, |e| hits.get(e as usize))
            } else {
                par_filter(&order.ids, |e| hits.get(e as usize) && !order.stale.get(e as usize))
            };
            if extra.is_empty() {
                main
            } else {
                sort_ids(idx, &mut extra, key);
                merge(idx, key, &main, &extra)
            }
        }
        None if k > limit && PRESORTED.contains(&key) => return later(),
        _ => {
            let mut ids: Vec<u32> = hits.iter().map(|e| e as u32).collect();
            sort_ids(idx, &mut ids, key);
            ids
        }
    };
    Ids { v: Arc::new(v), rev: desc, unsorted: false }
}

/// Merges the few new or changed hits `b` into the presorted hits `a` (both in `key` order): each of `b` finds its
/// place in `a` by binary search, and the result is written in parallel, a run of `a` then one of `b` at a time.
/// Comparing every element (a plain merge) would compare names millions of times for a handful of new files.
fn merge(idx: &Index, key: SortKey, a: &[u32], b: &[u32]) -> Vec<u32> {
    // Places in `a`, non-decreasing because `b` is sorted the same way.
    let pos: Vec<usize> = b.par_iter().map(|&x| a.partition_point(|&y| cmp_by(idx, key, y, x) == Ordering::Less)).collect();
    let total = a.len() + b.len();
    let mut out: Vec<u32> = Vec::with_capacity(total);
    {
        // Segment i: a[pos[i-1]..pos[i]] then b[i] (the last one: the rest of `a`).
        let mut spare: &mut [MaybeUninit<u32>] = &mut out.spare_capacity_mut()[..total];
        let mut parts = Vec::with_capacity(b.len() + 1);
        for i in 0..=b.len() {
            let from = if i == 0 { 0 } else { pos[i - 1] };
            let to = if i == b.len() { a.len() } else { pos[i] };
            let (head, tail) = spare.split_at_mut(to - from + (i < b.len()) as usize);
            parts.push((from, to, i, head));
            spare = tail;
        }
        parts.into_par_iter().for_each(|(from, to, i, slot)| {
            for (d, &s) in slot.iter_mut().zip(&a[from..to]) {
                d.write(s);
            }
            if i < b.len() {
                slot[to - from].write(b[i]);
            }
        });
    }
    // SAFETY: the segments cover all `total` slots, and each wrote all of its own.
    unsafe { out.set_len(total) };
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::tests::*;

    fn names(idx: &Index, ids: &[u32]) -> Vec<String> {
        ids.iter().map(|&e| String::from_utf8_lossy(idx.name(e)).into_owned()).collect()
    }

    #[test]
    fn orders_merge_new_and_stale() {
        let mut x = sample();
        let built = build(&x, &PRESORTED);
        x.sorts.install(built);
        let all = Bits::ones(x.len());
        let by_name = ordered(&x, &all, SortKey::Name, false).to_vec();
        assert_eq!(names(&x, &by_name)[..4], ["a.TXT", "C:", "D:", "Music"]);
        // A new file and a changed size after the build: still in the right place.
        let users = x.lookup(r"C:\Users").unwrap();
        x.push(users, b"b.txt", meta_file(1, 1));
        let np = x.lookup(r"C:\Windows\System32\notepad.exe").unwrap();
        x.set_meta(np, meta_file(9_000_000, 5));
        let all = Bits::ones(x.len());
        for key in [SortKey::Name, SortKey::Size, SortKey::Path, SortKey::Mtime] {
            let fast = ordered(&x, &all, key, false).to_vec();
            let mut slow: Vec<u32> = all.iter().map(|e| e as u32).collect();
            sort_ids(&x, &mut slow, key);
            assert_eq!(fast, slow, "{key:?}");
        }
        let by_size = ordered(&x, &all, SortKey::Size, true).to_vec();
        assert_eq!(names(&x, &by_size)[0], "C:");
        assert_eq!(names(&x, &by_size)[1], "Windows");
        let by_path = ordered(&x, &all, SortKey::Path, false).to_vec();
        assert_eq!(x.path(by_path[1]), r"C:\Users");
        assert_eq!(x.path(by_path[2]), r"C:\Users\a.TXT");
        assert_eq!(x.path(by_path[3]), r"C:\Users\b.txt");
    }

    #[test]
    fn searches_leave_huge_sorts_to_the_order_build() {
        let mut x = Index::new();
        let r = x.add_root("C:", meta_dir());
        for i in 0..6000u64 {
            x.push(r, format!("f{:05}.txt", (i * 7919) % 6000).as_bytes(), meta_file(i, i));
        }
        let all = Bits::ones(x.len());
        let slow = |x: &Index, key| {
            let mut v: Vec<u32> = Bits::ones(x.len()).iter().map(|e| e as u32).collect();
            sort_ids(x, &mut v, key);
            v
        };
        // No order yet: more hits than the limit come in index order, marked; fewer are sorted.
        let later = order_hits(&x, &all, SortKey::Name, false, 100);
        assert!(later.unsorted());
        assert_eq!(later.to_vec(), (0..x.len() as u32).collect::<Vec<_>>());
        let now = order_hits(&x, &all, SortKey::Name, false, 10_000);
        assert!(!now.unsorted());
        assert_eq!(now.to_vec(), slow(&x, SortKey::Name));
        // Keys that are never presorted are always sorted here.
        assert!(!order_hits(&x, &all, SortKey::Ext, false, 100).unsorted());
        // An order with many new entries after it: the same.
        x.sorts.install(build(&x, &PRESORTED));
        for i in 0..200u64 {
            x.push(r, format!("new{i}").as_bytes(), meta_file(i, i));
        }
        let all = Bits::ones(x.len());
        assert!(order_hits(&x, &all, SortKey::Name, false, 100).unsorted());
        let merged = order_hits(&x, &all, SortKey::Name, false, 1000);
        assert!(!merged.unsorted());
        assert_eq!(merged.to_vec(), slow(&x, SortKey::Name));
    }

    #[test]
    fn presorted_merge_matches_direct_sort() {
        // Enough entries that `ordered` takes the presorted path.
        let mut x = Index::new();
        let r = x.add_root("C:", meta_dir());
        for i in 0..6000u64 {
            let name = format!("f{:05}.{}", (i * 7919) % 6000, if i % 3 == 0 { "txt" } else { "bin" });
            x.push(r, name.as_bytes(), meta_file(i % 97, (i * 31) % 1000));
        }
        x.sorts.install(build(&x, &PRESORTED));
        let all = Bits::ones(x.len());
        for key in PRESORTED {
            // A clean order: the result is the order itself.
            let mut slow: Vec<u32> = all.iter().map(|e| e as u32).collect();
            sort_ids(&x, &mut slow, key);
            assert_eq!(ordered(&x, &all, key, false).to_vec(), slow, "{key:?} clean");
        }
        for i in 0..50u64 {
            x.push(r, format!("new{i}").as_bytes(), meta_file(i, i));
        }
        for e in (10..400).step_by(7) {
            x.set_meta(e, meta_file(1234, 4321));
        }
        let all = Bits::ones(x.len());
        for key in PRESORTED {
            let mut slow: Vec<u32> = all.iter().map(|e| e as u32).collect();
            sort_ids(&x, &mut slow, key);
            let folded = fold(&x, key).unwrap();
            assert_eq!(*folded.ids, slow, "{key:?} folded");
            let mut rev = slow.clone();
            rev.reverse();
            assert_eq!(ordered(&x, &all, key, true).to_vec(), rev, "{key:?} descending");
        }
    }
}
