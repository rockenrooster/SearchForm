//! Result order. Sorting millions of results per keystroke would cost more than finding them, so the index keeps
//! presorted orders (name, path, size, date modified) and a result is the order filtered by its hits.
//!
//! An order covers the entries that existed when it was built (`upto`). Entries added since, and entries whose
//! size or date changed since (`stale`), are sorted per query and merged in, until a rebuild in the background
//! takes them in. The Path order of the base is its ids, and its Name order comes with its names.

use std::cmp::Ordering;
use std::mem::MaybeUninit;
use std::ops::Range;
use std::sync::Arc;

use rayon::prelude::*;

use super::{Bits, Index, Names, cmp_name, cmp_nocase};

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

/// Entry ids in 3 bytes each (4 from 16.8 million entries on): the four orders are a fifth of the index.
#[derive(Default, Clone, PartialEq, Debug)]
pub struct Packed {
    /// One byte longer than the ids, so that any id can be read as 4 bytes. Empty: the ids are 0, 1, 2...
    bytes: Vec<u8>,
    len: usize,
    wide: bool,
}

impl Packed {
    /// `n`: how many entries there are (every id is below it).
    pub fn new(ids: impl ExactSizeIterator<Item = u32>, n: usize) -> Packed {
        let (len, wide) = (ids.len(), n > 1 << 24);
        let w = 3 + wide as usize;
        let mut bytes = Vec::with_capacity(len * w + 1);
        for e in ids {
            bytes.extend_from_slice(&e.to_le_bytes()[..w]);
        }
        bytes.push(0);
        Packed { bytes, len, wide }
    }

    /// 0, 1, 2... up to `len`.
    pub fn counting(len: usize) -> Packed {
        Packed { bytes: Vec::new(), len, wide: false }
    }

    /// From the index file: `len` ids in 3 (`wide`: 4) bytes each.
    pub fn read(r: &mut impl std::io::Read, len: usize, wide: bool) -> std::io::Result<Packed> {
        let mut bytes = vec![0; len * (3 + wide as usize) + 1];
        let end = bytes.len() - 1;
        r.read_exact(&mut bytes[..end])?;
        Ok(Packed { bytes, len, wide })
    }

    /// The ids' bytes as [`Packed::read`] takes them, and whether they are 4 each.
    pub fn as_bytes(&self) -> (&[u8], bool) {
        (&self.bytes[..self.len * self.width()], self.wide)
    }

    pub fn max(&self) -> Option<u32> {
        let mut max = None;
        self.each(0..self.len, |e| max = max.max(Some(e)));
        max
    }

    #[inline]
    fn width(&self) -> usize {
        3 + self.wide as usize
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn get(&self, i: usize) -> u32 {
        if self.bytes.is_empty() {
            return i as u32;
        }
        let p = i * self.width();
        let v = u32::from_le_bytes(self.bytes[p..p + 4].try_into().unwrap());
        if self.wide { v } else { v & 0xFF_FFFF }
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = u32> + '_ {
        (0..self.len).map(|i| self.get(i))
    }

    /// `f` on each id of `range`, in order.
    #[inline]
    pub(super) fn each(&self, range: Range<usize>, mut f: impl FnMut(u32)) {
        if self.bytes.is_empty() {
            return range.for_each(|i| f(i as u32));
        }
        let w = self.width();
        let bytes = &self.bytes[range.start * w..range.end * w];
        let word = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        if self.wide {
            return bytes.chunks_exact(4).for_each(|b| f(word(b)));
        }
        // Four ids from three words: every result filtered by name order goes through here.
        let four = bytes.chunks_exact(12);
        let last = four.remainder();
        for b in four {
            let (x, y, z) = (word(&b[0..4]), word(&b[4..8]), word(&b[8..12]));
            f(x & 0xFF_FFFF);
            f(x >> 24 | (y & 0xFFFF) << 8);
            f(y >> 16 | (z & 0xFF) << 16);
            f(z >> 8);
        }
        last.chunks_exact(3).for_each(|b| f(u32::from_le_bytes([b[0], b[1], b[2], 0])));
    }
}

#[derive(Default, Clone)]
pub struct Order {
    /// Shared with results that are the whole order (an empty search hands it out without copying).
    pub ids: Arc<Packed>,
    pub upto: u32,
    pub stale: Bits,
}

impl Order {
    /// The order of every one of `n` entries.
    pub fn new(ids: Vec<u32>, n: usize) -> Order {
        Order { ids: Arc::new(Packed::new(ids.into_iter(), n)), upto: n as u32, stale: Bits::new(n) }
    }

    fn touch(&mut self, e: usize) {
        if e < self.upto as usize {
            self.stale.set(e);
        }
    }

    /// Which of `hits` are new or changed since this order was made, for an index of `n` entries.
    fn since(&self, n: usize, hits: &Bits) -> Vec<u32> {
        let mut v: Vec<u32> = self.stale.iter().filter(|&e| hits.get(e)).map(|e| e as u32).collect();
        v.extend((self.upto as usize..n).filter(|&e| hits.get(e)).map(|e| e as u32));
        v
    }

    /// Is an entry one of `hits`, and where it was? (Looked up once for each of ten million.)
    fn still(&self, hits: &Bits) -> impl Fn(u32) -> bool + Sync + use<> {
        let mut b = hits.clone();
        b.and_not(&self.stale);
        move |e| b.get(e as usize)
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
    /// The orders a base comes with (see [`Index`]); the others are built later.
    pub fn laid_out(names: &Names) -> Sorts {
        let n = names.base();
        let order = |ids| Order { ids, upto: n as u32, stale: Bits::new(n) };
        Sorts { name: order(names.by_name().clone()), path: order(Arc::new(Packed::counting(n))), ..Default::default() }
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
            (key, Order::new(ids, n))
        })
        .collect()
}

/// The order with everything that changed since folded in (new entries placed, changed ones moved, deleted ones
/// dropped): one pass over the order instead of a full sort. None if `key` has no order yet.
pub fn fold(idx: &Index, key: SortKey) -> Option<Order> {
    let order = idx.sorts.get(key)?;
    let n = idx.len();
    let mut extra = order.since(n, &idx.alive);
    if key == SortKey::Path && extra.len() > 1 << 16 {
        return Some(Order::new(path_order(idx), n)); // (less work than building that many paths)
    }
    sort_ids(idx, &mut extra, key);
    let p = Patched::new(idx, key, &order.ids, order.still(&idx.alive), extra);
    Some(Order { ids: Arc::new(Packed::new(p.iter(false), n)), upto: n as u32, stale: Bits::new(n) })
}

/// Every live entry, depth first, each folder's children by name.
pub(super) fn path_order(idx: &Index) -> Vec<u32> {
    let base = idx.names.base() as u32;
    let mut out = Vec::with_capacity(idx.live);
    let mut roots: Vec<u32> = idx.roots.iter().map(|r| r.entry).filter(|&e| idx.is_alive(e)).collect();
    roots.sort_unstable_by(|&a, &b| cmp_name(idx.name(a), idx.name(b)));
    let mut stack: Vec<u32> = roots.into_iter().rev().collect();
    let mut kids = Vec::new();
    while let Some(e) = stack.pop() {
        out.push(e);
        kids.clear();
        kids.extend(idx.children(e));
        // (The base's are in order already, and come before any added since.)
        if kids.last().is_some_and(|&k| k >= base) {
            kids.sort_unstable_by(|&a, &b| cmp_name(idx.name(a), idx.name(b)));
        }
        stack.extend(kids.iter().rev());
    }
    out
}

/// Extension (after the last dot, so `.gitignore` is one), lowercase-compared; folders have none.
pub fn ext_of(name: &[u8]) -> &[u8] {
    memchr::memrchr(b'.', name).map_or(b"", |i| &name[i + 1..])
}

/// What entry `e` goes by when sorted by extension.
fn ext(idx: &Index, e: u32) -> &[u8] {
    if idx.is_dir(e) { b"" } else { ext_of(idx.name(e)) }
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
        SortKey::Size => idx.size(a).cmp(&idx.size(b)).then_with(tie),
        SortKey::Mtime => idx.mtime[i].cmp(&idx.mtime[j]).then_with(tie),
        SortKey::Ctime => idx.ctime[i].cmp(&idx.ctime[j]).then_with(tie),
        SortKey::Attr => idx.attr(a).cmp(&idx.attr(b)).then_with(tie),
        SortKey::Ext => {
            cmp_nocase(ext(idx, a), ext(idx, b)).then_with(|| cmp_by(idx, SortKey::Name, a, b))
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
        SortKey::Size => idx.size(a) == idx.size(b),
        SortKey::Mtime => idx.mtime[a as usize] == idx.mtime[b as usize],
        SortKey::Ctime => idx.ctime[a as usize] == idx.ctime[b as usize],
        SortKey::Attr => idx.attr(a) == idx.attr(b),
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

/// Sorts ids by `key` then id. Few enough: with each key read once, up front; building a whole order would need 16
/// bytes per entry for that, so it reads keys as it compares.
fn sort_by<K: Ord + Copy + Send + Sync>(ids: &mut [u32], key: impl Fn(u32) -> K + Sync) {
    if ids.len() > 1 << 20 {
        return ids.par_sort_unstable_by_key(|&e| (key(e), e));
    }
    let mut keyed: Vec<(K, u32)> = ids.par_iter().with_min_len(4096).map(|&e| (key(e), e)).collect();
    keyed.par_sort_unstable();
    for (d, (_, e)) in ids.iter_mut().zip(keyed) {
        *d = e;
    }
}

/// Sorts entry ids, in increasing order till now, by `key` (ascending), in parallel.
pub fn sort_ids(idx: &Index, ids: &mut [u32], key: SortKey) {
    debug_assert!(ids.is_sorted());
    if matches!(key, SortKey::Name | SortKey::Path | SortKey::Ext) {
        // Those of the base are sorted without reading their names; the others are put in between.
        let (laid_out, added) = ids.split_at_mut(ids.partition_point(|&e| (e as usize) < idx.names.base()));
        if !laid_out.is_empty() {
            let of = |e: u32| idx.names.of().get(e as usize);
            match key {
                SortKey::Name => sort_by(laid_out, of),
                SortKey::Ext => {
                    // The first eight bytes of the extension settle most comparisons, the name's number the rest.
                    let mut keyed: Vec<(u64, u32, u32)> = laid_out.par_iter().map(|&e| (prefix_key(ext(idx, e)), of(e), e)).collect();
                    keyed.par_sort_unstable_by(|x, y| {
                        let long = || if x.0 as u8 == 0 { Ordering::Equal } else { cmp_nocase(ext(idx, x.2), ext(idx, y.2)) };
                        x.0.cmp(&y.0).then_with(long).then_with(|| (x.1, x.2).cmp(&(y.1, y.2)))
                    });
                    laid_out.iter_mut().zip(keyed).for_each(|(d, k)| *d = k.2);
                }
                _ => {} // Path: laid out in it
            }
            if !added.is_empty() {
                sort_ids(idx, added, key);
                let all = merge(idx, key, laid_out, added);
                ids.copy_from_slice(&all);
            }
            return;
        }
    }
    match key {
        SortKey::Size => sort_by(ids, |e| idx.size(e)),
        SortKey::Mtime => sort_by(ids, |e| idx.mtime[e as usize]),
        SortKey::Ctime => sort_by(ids, |e| idx.ctime[e as usize]),
        SortKey::Attr => sort_by(ids, |e| idx.attr(e)),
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

/// The index's own order, but for the few entries that came, went or changed since it was made: everything there is, while
/// files change. (Copying ten million ids for that costs more than finding them, and a window shows fifty.)
struct Patched {
    order: Arc<Packed>,
    /// The places in it that don't count, each less the number of those before it.
    out: Vec<u32>,
    /// The entries put in between, and the rows they are at.
    extra: Vec<u32>,
    at: Vec<u32>,
}

impl Patched {
    /// `order` without the entries that don't pass `keep`, and with `extra` (in `key` order).
    fn new(idx: &Index, key: SortKey, order: &Arc<Packed>, keep: impl Fn(u32) -> bool + Sync, extra: Vec<u32>) -> Patched {
        const PART: usize = 1 << 16;
        let gone = |start: usize| {
            let (mut gone, mut i) = (Vec::new(), start as u32);
            order.each(start..(start + PART).min(order.len()), |e| {
                if !keep(e) {
                    gone.push(i);
                }
                i += 1;
            });
            gone
        };
        let out: Vec<Vec<u32>> = (0..order.len()).into_par_iter().step_by(PART).map(gone).collect();
        let out = out.into_iter().flatten().zip(0..).map(|(place, before)| place - before).collect();
        let mut p = Patched { order: order.clone(), out, extra: Vec::new(), at: Vec::new() };
        let kept = p.len();
        // Each finds its row by binary search, comparing only with entries that are in their right places.
        let row = |&x: &u32| {
            let (mut lo, mut hi) = (0, kept);
            while lo < hi {
                let mid = (lo + hi) / 2;
                if cmp_by(idx, key, p.kept(mid), x) == Ordering::Less { lo = mid + 1 } else { hi = mid }
            }
            lo as u32
        };
        let at: Vec<u32> = extra.par_iter().map(row).collect();
        p.at = at.into_iter().zip(0..).map(|(row, before)| row + before).collect();
        p.extra = extra;
        p
    }

    fn len(&self) -> usize {
        self.order.len() - self.out.len() + self.extra.len()
    }

    /// Entry `i` of the order without those that don't count.
    fn kept(&self, i: usize) -> u32 {
        self.order.get(i + self.out.partition_point(|&o| o as usize <= i))
    }

    fn get(&self, row: usize) -> u32 {
        let before = self.at.partition_point(|&a| (a as usize) < row);
        if self.at.get(before) == Some(&(row as u32)) { self.extra[before] } else { self.kept(row - before) }
    }

    /// All of it, forwards or backwards: [`Patched::get`] for one row after the other, without searching for each.
    fn iter(&self, rev: bool) -> impl ExactSizeIterator<Item = u32> + '_ {
        // From where it was, on or back to the first in `v` that isn't `before`.
        fn step(v: &[u32], mut i: usize, before: impl Fn(usize) -> bool) -> usize {
            while i < v.len() && before(v[i] as usize) {
                i += 1;
            }
            while i > 0 && !before(v[i - 1] as usize) {
                i -= 1;
            }
            i
        }
        let (n, mut extra, mut out) = (self.len(), 0, 0);
        (0..n).map(move |row| {
            let row = if rev { n - 1 - row } else { row };
            extra = step(&self.at, extra, |a| a < row);
            if self.at.get(extra) == Some(&(row as u32)) {
                return self.extra[extra];
            }
            let i = row - extra;
            out = step(&self.out, out, |o| o <= i);
            self.order.get(i + out)
        })
    }
}

/// Result ids in order: possibly the index's own presorted order (shared, not copied), read backwards for a
/// descending sort.
#[derive(Clone, Default)]
pub struct Ids {
    v: Held,
    rev: bool,
    /// In index order, not sorted yet (see [`ordered_for_search`]).
    unsorted: bool,
}

#[derive(Clone)]
enum Held {
    Own(Arc<Vec<u32>>),
    /// The index's own order.
    Order(Arc<Packed>),
    Patched(Arc<Patched>),
}

impl Default for Held {
    fn default() -> Held {
        Held::Own(Arc::default())
    }
}

impl Ids {
    fn own(v: Vec<u32>, rev: bool, unsorted: bool) -> Ids {
        Ids { v: Held::Own(Arc::new(v)), rev, unsorted }
    }

    pub fn unsorted(&self) -> bool {
        self.unsorted
    }

    pub fn len(&self) -> usize {
        match &self.v {
            Held::Own(v) => v.len(),
            Held::Order(p) => p.len(),
            Held::Patched(p) => p.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn get(&self, row: usize) -> Option<u32> {
        let n = self.len();
        (row < n).then(|| {
            let i = if self.rev { n - 1 - row } else { row };
            match &self.v {
                Held::Own(v) => v[i],
                Held::Order(p) => p.get(i),
                Held::Patched(p) => p.get(i),
            }
        })
    }

    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        let patched = if let Held::Patched(p) = &self.v { Some(p.iter(self.rev)) } else { None };
        let plain = if patched.is_none() { self.len() } else { 0 };
        patched.into_iter().flatten().chain((0..plain).map(|i| self.get(i).unwrap()))
    }

    pub fn to_vec(&self) -> Vec<u32> {
        self.iter().collect()
    }

    /// The row of an entry in these results, which are in `key` order, found by comparing. None if it isn't in them, or not
    /// where `idx` says now that it belongs.
    fn row_of(&self, idx: &Index, key: SortKey, e: u32) -> Option<usize> {
        let row = |i: usize| if self.rev { self.len() - 1 - i } else { i };
        let before = |x: u32| if self.unsorted { x < e } else { cmp_by(idx, key, x, e) == Ordering::Less };
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if before(self.get(row(mid))?) { lo = mid + 1 } else { hi = mid }
        }
        (lo < self.len() && self.get(row(lo)) == Some(e)).then(|| row(lo))
    }

    /// Where some entries of `idx` are in these results, which it was searched for in `key` order: each with its row, those
    /// that aren't there left out. A few are looked up one by one; only if one isn't where it belongs (it changed since the
    /// search) are all rows walked through, which can be ten million.
    pub fn rows_of(&self, idx: &Index, key: SortKey, entries: &[u32]) -> Vec<(usize, u32)> {
        let few = entries.len() <= 1000;
        let mut rows = Vec::with_capacity(entries.len());
        let mut left = std::collections::HashSet::new();
        for &e in entries.iter().filter(|&&e| idx.is_alive(e)) {
            match self.row_of(idx, key, e).filter(|_| few) {
                Some(row) => rows.push((row, e)),
                None => _ = left.insert(e),
            }
        }
        for (row, e) in self.iter().enumerate() {
            if left.is_empty() {
                break;
            }
            if left.remove(&e) {
                rows.push((row, e));
            }
        }
        rows
    }
}

/// Keeps the ids of `src` that pass `keep`, in order, in parallel: count per chunk, then each chunk writes its
/// own slice of the result (no joining copy).
fn par_filter(src: &Packed, keep: impl Fn(u32) -> bool + Sync) -> Vec<u32> {
    const PART: usize = 1 << 16;
    let parts: Vec<Range<usize>> = (0..src.len()).step_by(PART).map(|a| a..(a + PART).min(src.len())).collect();
    let counts: Vec<usize> = parts
        .par_iter()
        .map(|r| {
            let mut n = 0;
            src.each(r.clone(), |e| n += keep(e) as usize);
            n
        })
        .collect();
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
        parts.into_par_iter().zip(slots).for_each(|(r, slot)| {
            let mut i = 0;
            src.each(r, |e| {
                if keep(e) {
                    slot[i].write(e);
                    i += 1;
                }
            });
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
    // More than this are taken out of the presorted order in one walk over it; fewer are sorted faster (measured).
    let few = 4096 + n / if key == SortKey::Path { 256 } else { 64 };
    let all = || {
        let mut ids = Vec::with_capacity(k);
        ids.extend(hits.iter().map(|e| e as u32));
        ids
    };
    let later = || Ids::own(all(), desc, true);
    let v = match idx.sorts.get(key) {
        Some(order) if k > few => {
            let clean = order.upto as usize == n && !order.stale.any();
            // Everything there is (an empty search): the order itself,
            if clean && k == order.ids.len() && k == idx.live {
                return Ids { v: Held::Order(order.ids.clone()), rev: desc, unsorted: false };
            }
            // New and stale hits: sorted here and merged in.
            let mut extra = order.since(n, hits);
            if extra.len() > limit {
                return later();
            }
            sort_ids(idx, &mut extra, key);
            // or that and what is different.
            if k == idx.live {
                let p = Patched::new(idx, key, &order.ids, order.still(hits), extra);
                return Ids { v: Held::Patched(Arc::new(p)), rev: desc, unsorted: false };
            }
            let main = par_filter(&order.ids, order.still(hits));
            if extra.is_empty() { main } else { merge(idx, key, &main, &extra) }
        }
        None if k > limit && PRESORTED.contains(&key) => return later(),
        _ => {
            let mut ids = all();
            sort_ids(idx, &mut ids, key);
            ids
        }
    };
    Ids::own(v, desc, false)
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
    use crate::index::Meta;
    use crate::index::tests::*;

    fn names(idx: &Index, ids: &[u32]) -> Vec<String> {
        ids.iter().map(|&e| String::from_utf8_lossy(idx.name(e)).into_owned()).collect()
    }

    #[test]
    fn packed_ids_in_three_or_four_bytes() {
        for n in [1usize << 24, (1 << 24) + 1] {
            let ids: Vec<u32> = (0..1000u32).map(|i| i.wrapping_mul(16_777) % n as u32).chain([n as u32 - 1, 0]).collect();
            let p = Packed::new(ids.iter().copied(), n);
            let (bytes, wide) = p.as_bytes();
            assert_eq!(wide, n > 1 << 24);
            assert_eq!(p.iter().collect::<Vec<_>>(), ids);
            let mut some = Vec::new();
            p.each(3..700, |e| some.push(e));
            assert_eq!(some, ids[3..700]);
            assert_eq!(Packed::read(&mut &bytes[..], ids.len(), wide).unwrap(), p);
            assert!(Packed::read(&mut &bytes[..], ids.len() + 1, wide).is_err());
            assert_eq!(p.max(), Some(n as u32 - 1));
        }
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
    fn by_extension_in_any_case() {
        let mut x = Index::new();
        let r = x.add_root("C:", meta_dir());
        for name in ["b.JPG", "c.jpg", "a.jpg", "d", "e.jpgx", "f.longextension2", "g.LongExtension1", "h.longextension1"] {
            x.push(r, name.as_bytes(), meta_file(1, 1));
        }
        x.push(r, b"folder.jpg", meta_dir());
        let want = ["C:", "d", "folder.jpg", "a.jpg", "b.JPG", "c.jpg", "e.jpgx", "g.LongExtension1", "h.longextension1", "f.longextension2"];
        for x in [x.compacted(), x] {
            assert_eq!(names(&x, &ordered(&x, &Bits::ones(x.len()), SortKey::Ext, false).to_vec()), want);
        }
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

    /// Rows found by comparing are those a walk through all of them finds: in every order and both directions, with many
    /// that compare the same, in results that are the index's own order, that and a patch, copied, or not sorted yet, and
    /// after files have changed, gone and come since the search.
    #[test]
    fn rows_of_entries() {
        let mut x = Index::new();
        let r = x.add_root("C:", meta_dir());
        let mut dirs = vec![r];
        for i in 0..6000u64 {
            let (parent, name) = (dirs[i as usize % dirs.len()], format!("{}{}.{}", if i % 2 == 0 { "f" } else { "F" }, i % 1500, ["txt", "BIN", "bin"][i as usize % 3]));
            if i % 50 == 0 {
                dirs.push(x.push(parent, format!("Dir{i}").as_bytes(), meta_dir()));
            } else {
                x.push(parent, name.as_bytes(), Meta { attr: 0x20 | (i as u32 % 3), ..meta_file(i % 40, i % 70) });
            }
        }
        x.compact();
        x.sorts.install(build(&x, &PRESORTED));
        for step in 0..3 {
            if step > 0 {
                (0..40).for_each(|i| _ = x.push(i % 30, format!("new{step}{}", i % 7).as_bytes(), meta_file(3, 3)));
                (100..2000).step_by(37).for_each(|e| x.set_meta(e, meta_file(7, 8 + step)));
            }
            let mut some = x.alive.clone();
            (0..x.len()).step_by(3).for_each(|e| some.clear(e));
            for (hits, key, desc) in [&x.alive, &some].into_iter().flat_map(|h| SortKey::ALL.into_iter().flat_map(move |k| [(h, k, false), (h, k, true)])) {
                for unsorted in [false, true] {
                    let ids = if unsorted { Ids::own(hits.iter().map(|e| e as u32).collect(), desc, true) } else { ordered(&x, hits, key, desc) };
                    let all: Vec<u32> = (0..x.len() as u32).step_by(7).collect();
                    let walk = |of: &[u32]| ids.iter().enumerate().filter(|(_, e)| of.contains(e)).collect::<Vec<_>>();
                    let sorted = |mut v: Vec<(usize, u32)>| (v.sort_unstable(), v).1;
                    assert_eq!(sorted(ids.rows_of(&x, key, &all)), walk(&all), "{key:?} {desc} {unsorted}");
                    // By comparing alone, where nothing has changed since.
                    assert!(all.iter().all(|&e| ids.row_of(&x, key, e).is_some() == hits.get(e as usize)), "{key:?} {desc} {unsorted}");
                }
            }
        }
        // Something changes after the search.
        for key in SortKey::ALL {
            let hits = x.alive.clone();
            let ids = ordered(&x, &hits, key, key == SortKey::Mtime);
            let asked: Vec<u32> = (1..400).step_by(3).collect();
            asked.iter().step_by(2).for_each(|&e| x.set_meta(e, meta_file(1_000_000 + e as u64, 500 + e as u64)));
            let gone = asked[9];
            x.kill(gone);
            let new = x.push(0, b"after it", meta_file(1, 1));
            let want: Vec<(usize, u32)> = ids.iter().enumerate().filter(|(_, e)| asked.contains(e) && x.is_alive(*e)).collect();
            let mut rows = ids.rows_of(&x, key, &[&asked[..], &[new]].concat());
            rows.sort_unstable();
            assert_eq!(rows, want, "{key:?}");
        }
        assert!(Ids::default().rows_of(&x, SortKey::Name, &[1, 2]).is_empty());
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
        // Some are gone, too: the first and last of an order, some in a row, a new one and a changed one.
        for gone in [0, 1, 2] {
            if gone > 0 {
                let by = |key: SortKey| x.sorts.get(key).unwrap().ids.clone();
                let (name, mtime) = (by(SortKey::Name), by(SortKey::Mtime));
                let ends = [name.get(name.len() - 1), mtime.get(0), mtime.get(mtime.len() - 1), 17, x.len() as u32 - 3];
                let row = 500 * gone as usize..530 * gone as usize;
                let dead: Vec<u32> = ends.into_iter().chain(row.map(|i| mtime.get(i))).filter(|&e| e != r).collect();
                x.kill_all(&dead);
            }
            let all = x.alive.clone();
            for key in PRESORTED {
                let mut slow: Vec<u32> = all.iter().map(|e| e as u32).collect();
                sort_ids(&x, &mut slow, key);
                let folded = fold(&x, key).unwrap();
                assert_eq!(folded.ids.iter().collect::<Vec<_>>(), slow, "{key:?} folded");
                for desc in [false, true] {
                    let ids = ordered(&x, &all, key, desc);
                    assert!(matches!(ids.v, Held::Patched(_)), "not copied");
                    assert_eq!(ids.to_vec(), slow, "{key:?} descending: {desc}");
                    assert_eq!((0..=ids.len()).map_while(|row| ids.get(row)).collect::<Vec<_>>(), slow);
                    // The same for part of it, which is copied.
                    let mut some = all.clone();
                    (0..x.len()).step_by(9).for_each(|e| some.clear(e));
                    let want: Vec<u32> = slow.iter().copied().filter(|&e| some.get(e as usize)).collect();
                    assert_eq!(ordered(&x, &some, key, desc).to_vec(), want, "{key:?} some, descending: {desc}");
                    slow.reverse();
                }
            }
        }
    }
}
