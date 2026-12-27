//! The index: every file and folder of the indexed roots, held as columns (an entry is an index into each).
//!
//! - Entries up to the *base* were laid out by a compaction: depth first, each folder's children by name. Their order
//!   alone tells which folder holds what ([`Kids`]) and is their Path order, and each different name is kept once
//!   ([`names`]). Entries after them, the *tail*, are only appended: a new or renamed file is a new entry and a
//!   deleted one is cleared from `alive`, so a parent's id is always lower than its children's.
//! - Names with letters that count as others in a search (`über` for `uber`) are kept a second time, the way they are
//!   searched for ([`letters`]).
//! - Folders carry the total size of everything below them (folder sizes, kept as files change).
//! - Columns are as narrow as the values allow, for memory and scan speed: sizes in 4 bytes (the few from 4 GiB up
//!   in a map), dates in 4 (seconds since 1970), attributes in 1 (their few distinct sets in a table).
//! - `compact` drops dead entries and lays all the rest out as a new base.

pub mod bits;
pub mod letters;
pub mod names;
pub mod sort;
pub mod store;

use std::cmp::Ordering;
use std::collections::HashMap;

pub use bits::Bits;
pub use names::Names;
pub use sort::Sorts;

pub const NONE: u32 = u32::MAX;
pub const ATTR_READONLY: u32 = 0x1;
pub const ATTR_HIDDEN: u32 = 0x2;
pub const ATTR_SYSTEM: u32 = 0x4;
pub const ATTR_DIR: u32 = 0x10;
pub const ATTR_REPARSE: u32 = 0x400;

/// In `sizes`: the size is in `big`.
const BIG: u32 = u32::MAX;
/// In `attr_ix`: the attributes are in `attr_odd` (only once there are 255 other distinct sets).
const ODD: u8 = u8::MAX;
/// 1970-01-01 (UTC) as a FILETIME.
const EPOCH: u64 = 116_444_736_000_000_000;

/// A FILETIME as whole seconds since 1970, the way the index keeps dates (4 bytes reach the year 2106; they are
/// shown to the minute). No date (0), or one before 1970, is 0.
pub fn secs(ft: u64) -> u32 {
    (ft.saturating_sub(EPOCH) / 10_000_000).min(u32::MAX as u64) as u32
}

/// [`secs`] back as a FILETIME (0 stays 0: no date).
pub fn filetime(s: u32) -> u64 {
    if s == 0 { 0 } else { EPOCH + s as u64 * 10_000_000 }
}

/// The first of those seconds that isn't before a FILETIME.
pub fn secs_from(ft: u64) -> u64 {
    if ft == 0 { 0 } else { ft.saturating_sub(EPOCH).div_ceil(10_000_000).max(1) }
}

/// Entries a full column gets room for at once: growing copies every column, and searches wait for it.
fn room(n: usize) -> usize {
    (n / 32).max(4096)
}

/// The same for the names buffer, in bytes.
fn name_room(len: usize) -> usize {
    (len / 32).max(1 << 16)
}

/// Size, times and attributes of one file or folder, as the file system reports them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Meta {
    pub size: u64,
    /// FILETIME (100 ns since 1601, UTC).
    pub mtime: u64,
    pub ctime: u64,
    pub attr: u32,
}

/// One source of change records for a root: a volume's USN journal and the part of that volume the root shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Source {
    /// `\\?\Volume{guid}\`
    pub volume: String,
    /// The folder on that volume that is the root (`\PoolPart.xxxx` for a DrivePool member), or "".
    pub prefix: String,
    pub journal_id: u64,
    /// Where reading resumes (the journal position the index is up to date with).
    pub next_usn: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Root {
    pub entry: u32,
    /// `C:`, `D:` or a folder such as `E:\Photos`: no trailing backslash.
    pub path: String,
    /// Empty when the root has no journal (non-NTFS, network): watched with ReadDirectoryChangesW instead.
    pub sources: Vec<Source>,
    /// A StableBit DrivePool pool (indexed through the pool, kept current through its member disks).
    pub pool: bool,
    /// An NTFS volume without a change journal (a mounted image, mostly): it is read whole whenever it comes, so nothing
    /// of it is kept while it is away.
    pub transient: bool,
}

/// Which entries are in which folder.
#[derive(Default)]
struct Kids {
    /// Per entry of the base: is anything of the base in it? That follows it, up to where its tree ends: `ends` has
    /// where, for each entry with this bit, `rank` how many of them there are before each word of these bits.
    holds: Bits,
    rank: Vec<u32>,
    ends: Vec<u32>,
    /// Entries after the base are linked: `latest` has the last one added to each of them that is a folder, `adopted`
    /// that for folders of the base, and `before` the one added to the same folder before each.
    latest: Vec<u32>,
    adopted: HashMap<u32, u32>,
    before: Vec<u32>,
}

impl Kids {
    /// For a base with these parents; None if it isn't laid out depth first.
    fn laid_out(parent: &[u32]) -> Option<Kids> {
        let n = parent.len();
        let mut k = Kids { holds: Bits::new(n), ..Default::default() };
        // The folders whose trees aren't complete yet, each with its place in `ends`.
        let mut open: Vec<(u32, usize)> = Vec::new();
        for (e, &p) in parent.iter().enumerate() {
            while let Some(&(_, at)) = open.last().filter(|o| o.0 != p) {
                k.ends[at] = e as u32;
                open.pop();
            }
            if p != NONE && open.is_empty() {
                return None;
            }
            if parent.get(e + 1) == Some(&(e as u32)) {
                k.holds.set(e);
                open.push((e as u32, k.ends.len()));
                k.ends.push(n as u32);
            }
        }
        let mut count = 0;
        for w in k.holds.words() {
            k.rank.push(count);
            count += w.count_ones();
        }
        k.ends.shrink_to_fit();
        Some(k)
    }

    /// Where the tree of entry `e` of the base ends (at the next entry, if nothing is in it).
    #[inline]
    fn end(&self, e: u32) -> u32 {
        let (w, bit) = (self.holds.words()[e as usize / 64], e % 64);
        if w >> bit & 1 == 0 {
            return e + 1;
        }
        self.ends[(self.rank[e as usize / 64] + (w & ((1 << bit) - 1)).count_ones()) as usize]
    }

    /// The last entry added to folder `p` after the base.
    fn last(&self, p: u32, base: u32) -> u32 {
        match p.checked_sub(base) {
            Some(i) => self.latest[i as usize],
            None => self.adopted.get(&p).copied().unwrap_or(NONE),
        }
    }

    /// Links entry `e` (after the base) into its folder.
    fn link(&mut self, e: u32, p: u32, base: u32) {
        if p == NONE {
            return;
        }
        self.before[(e - base) as usize] = self.last(p, base);
        match p.checked_sub(base) {
            Some(i) => self.latest[i as usize] = e,
            None => _ = self.adopted.insert(p, e),
        }
    }

    /// Takes the entries that aren't `alive` out of folder `p`'s list, which would only get longer in a folder where
    /// files come and go. (The dead of the base are passed over until the next compaction.)
    fn prune(&mut self, p: u32, base: u32, alive: &Bits) {
        let (mut e, mut latest, mut kept) = (self.last(p, base), NONE, NONE);
        while e != NONE {
            let next = std::mem::replace(&mut self.before[(e - base) as usize], NONE);
            if alive.get(e as usize) {
                match kept {
                    NONE => latest = e,
                    k => self.before[(k - base) as usize] = e,
                }
                kept = e;
            }
            e = next;
        }
        match p.checked_sub(base) {
            Some(i) => self.latest[i as usize] = latest,
            None if latest == NONE => _ = self.adopted.remove(&p),
            None => _ = self.adopted.insert(p, latest),
        }
    }
}

#[derive(Default)]
pub struct Index {
    pub names: Names,
    pub parent: Vec<u32>,
    kids: Kids,
    /// Sizes below 4 GiB; [`BIG`] for the few from there up, which are in `big` (see [`Index::size`]).
    sizes: Vec<u32>,
    big: HashMap<u32, u64>,
    /// Seconds since 1970 (see [`secs`]).
    pub mtime: Vec<u32>,
    pub ctime: Vec<u32>,
    /// Attributes as positions in `attr_sets` (see [`Index::attr`]).
    attr_ix: Vec<u8>,
    attr_sets: Vec<u32>,
    attr_find: HashMap<u32, u8>,
    attr_odd: HashMap<u32, u32>,
    pub alive: Bits,
    pub live: usize,
    pub roots: Vec<Root>,
    pub sorts: Sorts,
    /// Bumped by every change, so a window showing results knows to search again.
    pub changes: u64,
    /// Bumped when ids are renumbered (`compact`, a reload): results from before are void.
    pub epoch: u64,
}

impl Index {
    pub fn new() -> Index {
        Index::default()
    }

    pub fn len(&self) -> usize {
        self.parent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.parent.is_empty()
    }

    #[inline]
    pub fn name(&self, e: u32) -> &[u8] {
        self.names.get(e as usize)
    }

    #[inline]
    pub fn is_dir(&self, e: u32) -> bool {
        self.attr(e) & ATTR_DIR != 0
    }

    #[inline]
    pub fn size(&self, e: u32) -> u64 {
        match self.sizes[e as usize] {
            BIG => self.big.get(&e).copied().unwrap_or(BIG as u64),
            s => s as u64,
        }
    }

    pub(crate) fn set_size(&mut self, e: u32, v: u64) {
        let s = &mut self.sizes[e as usize];
        if v >= BIG as u64 {
            *s = BIG;
            self.big.insert(e, v);
        } else {
            if *s == BIG {
                self.big.remove(&e);
            }
            *s = v as u32;
        }
    }

    #[inline]
    pub fn attr(&self, e: u32) -> u32 {
        match self.attr_ix[e as usize] {
            ODD => self.attr_odd.get(&e).copied().unwrap_or(0),
            i => self.attr_sets[i as usize],
        }
    }

    /// The entries with a size in `lo..=hi`.
    pub fn with_size(&self, lo: u64, hi: u64) -> Bits {
        let (from, to) = (lo.min(BIG as u64) as u32, hi.min(BIG as u64) as u32);
        let mut b = Bits::of(&self.sizes, |s| s >= from && s <= to);
        self.big.iter().for_each(|(&e, s)| b.put(e as usize, (lo..=hi).contains(s)));
        b
    }

    /// The entries whose attributes pass `f`.
    pub fn with_attr(&self, f: impl Fn(u32) -> bool) -> Bits {
        let mut pass = [false; 256];
        pass.iter_mut().zip(&self.attr_sets).for_each(|(p, &a)| *p = f(a));
        let mut b = Bits::of(&self.attr_ix, |i| pass[i as usize]);
        self.attr_odd.iter().for_each(|(&e, &a)| b.put(e as usize, f(a)));
        b
    }

    fn set_attr(&mut self, e: u32, a: u32) {
        if self.attr_ix[e as usize] == ODD {
            self.attr_odd.remove(&e);
        }
        self.attr_ix[e as usize] = self.attr_set(a);
        if self.attr_ix[e as usize] == ODD {
            self.attr_odd.insert(e, a);
        }
    }

    /// The number of an attribute set in `attr_sets`, added if it is new; ODD once there is no room for it.
    fn attr_set(&mut self, a: u32) -> u8 {
        if let Some(&i) = self.attr_find.get(&a) {
            return i;
        }
        if self.attr_sets.len() == ODD as usize {
            return ODD;
        }
        let i = self.attr_sets.len() as u8;
        self.attr_sets.push(a);
        self.attr_find.insert(a, i);
        i
    }

    #[inline]
    pub fn is_alive(&self, e: u32) -> bool {
        self.alive.get(e as usize)
    }

    pub fn meta(&self, e: u32) -> Meta {
        let i = e as usize;
        Meta { size: self.size(e), mtime: filetime(self.mtime[i]), ctime: filetime(self.ctime[i]), attr: self.attr(e) }
    }

    /// Room for more entries without letting every column double at once: doubling them all would commit hundreds
    /// of megabytes for a handful of new files. (A loaded index has room already.)
    fn grow(&mut self) {
        let n = self.parent.len();
        if self.parent.capacity() == n {
            let more = room(n);
            for v in [&mut self.parent, &mut self.sizes, &mut self.mtime, &mut self.ctime] {
                v.reserve_exact(more);
            }
            self.attr_ix.reserve_exact(more);
        }
    }

    /// Appends an entry without updating folder sizes (bulk builds call [`Index::finish_folder_sizes`]).
    pub fn push_raw(&mut self, parent: u32, name: &[u8], meta: Meta) -> u32 {
        self.grow();
        let e = self.parent.len() as u32;
        self.names.push(name);
        self.parent.push(parent);
        self.kids.latest.push(NONE);
        self.kids.before.push(NONE);
        self.kids.link(e, parent, self.names.base() as u32);
        self.sizes.push(0);
        self.mtime.push(secs(meta.mtime));
        self.ctime.push(secs(meta.ctime));
        self.attr_ix.push(0);
        self.set_attr(e, meta.attr);
        if meta.attr & ATTR_DIR == 0 {
            self.set_size(e, meta.size);
        }
        self.alive.resize(e as usize + 1);
        self.alive.set(e as usize);
        self.live += 1;
        self.changes += 1;
        e
    }

    /// Appends an entry and adds a file's size to the folders above it.
    pub fn push(&mut self, parent: u32, name: &[u8], meta: Meta) -> u32 {
        let e = self.push_raw(parent, name, meta);
        let s = self.size(e);
        if s != 0 {
            self.add_to_ancestors(parent, s as i64);
        }
        e
    }

    /// Folder sizes from scratch (children always come after their parent).
    pub fn finish_folder_sizes(&mut self) {
        for e in 0..self.len() as u32 {
            if self.is_dir(e) {
                self.set_size(e, 0);
            }
        }
        for e in (0..self.len() as u32).rev() {
            let p = self.parent[e as usize];
            let s = self.size(e);
            if p != NONE && s != 0 && self.is_alive(e) {
                self.set_size(p, self.size(p) + s);
            }
        }
    }

    /// Adds `delta` to the sizes of `p` and the folders above it.
    pub(crate) fn add_to_ancestors(&mut self, mut p: u32, delta: i64) {
        while p != NONE {
            self.set_size(p, (self.size(p) as i64 + delta).max(0) as u64);
            self.sorts.touch_size(p as usize);
            p = self.parent[p as usize];
        }
    }

    /// New size, times and attributes for an existing entry.
    pub fn set_meta(&mut self, e: u32, meta: Meta) {
        let i = e as usize;
        let dir = self.is_dir(e);
        let old = self.size(e);
        if !dir && old != meta.size {
            self.set_size(e, meta.size);
            self.sorts.touch_size(i);
            self.add_to_ancestors(self.parent[i], meta.size as i64 - old as i64);
        }
        let mtime = secs(meta.mtime);
        if self.mtime[i] != mtime {
            self.mtime[i] = mtime;
            self.sorts.touch_mtime(i);
        }
        self.ctime[i] = secs(meta.ctime);
        // A folder stays a folder: a type change arrives as a delete and a create.
        self.set_attr(e, (meta.attr & !ATTR_DIR) | if dir { ATTR_DIR } else { 0 });
        self.changes += 1;
    }

    /// Removes `e` and everything below it.
    pub fn kill(&mut self, e: u32) {
        self.kill_all(&[e]);
    }

    /// Removes entries with everything below them.
    pub fn kill_all(&mut self, gone: &[u32]) {
        let base = self.names.base() as u32;
        let mut folders = Vec::new();
        for &e in gone {
            // (Already gone with a folder above it, removed before.)
            if self.is_alive(e) {
                let (p, freed) = (self.parent[e as usize], self.size(e) as i64);
                let below = self.below(e);
                self.bury(&below);
                if freed != 0 {
                    self.add_to_ancestors(p, -freed);
                }
                if e >= base && p != NONE {
                    folders.push(p);
                }
            }
        }
        folders.sort_unstable();
        folders.dedup();
        for p in folders {
            self.kids.prune(p, base, &self.alive);
        }
        self.changes += 1;
    }

    /// `e` and every live entry below it.
    pub fn below(&self, e: u32) -> Vec<u32> {
        let mut out = vec![e];
        let mut i = 0;
        while i < out.len() {
            out.extend(self.children(out[i]));
            i += 1;
        }
        out
    }

    /// [`Index::append`] for a folder: the part's one root becomes a child of `parent`.
    pub fn graft(&mut self, parent: u32, part: Index) {
        let e = self.len() as u32 + part.roots[0].entry;
        self.append(part);
        self.roots.pop();
        self.parent[e as usize] = parent;
        self.kids.link(e, parent, self.names.base() as u32);
        let s = self.size(e);
        if s != 0 {
            self.add_to_ancestors(parent, s as i64);
        }
    }

    /// Marks entries dead: a whole tree from [`Index::below`], found beforehand so that searches wait only for this.
    /// The sizes of the folders above must be put right by the caller; a root has none.
    pub fn bury(&mut self, tree: &[u32]) {
        for &e in tree {
            if self.alive.get(e as usize) {
                self.alive.clear(e as usize);
                self.live -= 1;
            }
        }
        self.changes += 1;
    }

    /// Adds another index's entries, roots included, after this one's: a drive read on its own joins in one copy,
    /// rather than keeping searches waiting for millions of single additions.
    pub fn append(&mut self, part: Index) {
        let n = part.len();
        let from = self.len() as u32;
        if self.parent.capacity() - self.len() < n {
            let more = n + room(self.len() + n);
            for v in [&mut self.parent, &mut self.sizes, &mut self.mtime, &mut self.ctime] {
                v.reserve_exact(more);
            }
            self.attr_ix.reserve_exact(more);
        }
        self.names.append(&part.names); // (never compacted: all its entries are linked)
        let id = |e: &u32| if *e == NONE { NONE } else { *e + from };
        self.parent.extend(part.parent.iter().map(id));
        self.kids.latest.extend(part.kids.latest.iter().map(id));
        self.kids.before.extend(part.kids.before.iter().map(id));
        self.sizes.extend_from_slice(&part.sizes);
        self.big.extend(part.big.iter().map(|(&e, &v)| (e + from, v)));
        self.mtime.extend_from_slice(&part.mtime);
        self.ctime.extend_from_slice(&part.ctime);
        // Its attribute sets under this index's numbers; an entry with one that has none here is set on its own.
        let sets: Vec<u8> = part.attr_sets.iter().map(|&a| self.attr_set(a)).collect();
        for (e, &i) in (from..).zip(&part.attr_ix) {
            let i = if i == ODD { ODD } else { sets[i as usize] };
            self.attr_ix.push(i);
            if i == ODD {
                self.attr_ix[e as usize] = 0;
                self.set_attr(e, part.attr(e - from));
            }
        }
        self.alive.resize(self.len());
        for e in part.alive.iter() {
            self.alive.set(e + from as usize);
        }
        self.live += part.live;
        self.roots.extend(part.roots.into_iter().map(|r| Root { entry: r.entry + from, ..r }));
        self.changes += 1;
    }

    /// What is in folder `e` (live entries).
    pub fn children(&self, e: u32) -> impl Iterator<Item = u32> + '_ {
        let base = self.names.base() as u32;
        let (mut c, end) = if e < base { (e + 1, self.kids.end(e)) } else { (0, 0) };
        let laid_out = std::iter::from_fn(move || {
            let this = (c < end).then_some(c)?;
            c = self.kids.end(this);
            Some(this)
        });
        let mut added = self.kids.last(e, base);
        let linked = std::iter::from_fn(move || {
            let this = (added != NONE).then_some(added)?;
            added = self.kids.before[(this - base) as usize];
            Some(this)
        });
        laid_out.chain(linked).filter(|&c| self.is_alive(c))
    }

    /// Is anything in folder `e`? (If something is, it is mostly the next entry.)
    pub fn has_children(&self, e: u32) -> bool {
        let next = e + 1;
        (self.parent.get(next as usize) == Some(&e) && self.is_alive(next)) || self.children(e).next().is_some()
    }

    /// Marks in `out` everything below the entries in `tops` (dead entries as well).
    pub fn mark_below(&self, tops: &Bits, out: &mut Bits) {
        let base = self.names.base();
        let mut to = 0;
        for e in tops.iter_in(0..base) {
            // (What is in a folder already marked is marked.)
            if e >= to {
                to = self.kids.end(e as u32) as usize;
                out.set_range(e + 1, to);
            }
        }
        for e in base..self.len() {
            let p = self.parent[e] as usize;
            if self.parent[e] != NONE && (out.get(p) || tops.get(p)) {
                out.set(e);
            }
        }
    }

    /// How many live entries are below `e`.
    pub fn count_below(&self, e: u32) -> usize {
        let (mut top, mut below) = (Bits::new(self.len()), Bits::new(self.len()));
        top.set(e as usize);
        self.mark_below(&top, &mut below);
        below.and(&self.alive);
        below.count()
    }

    /// The child of `parent` with this name: spelled the same if there is one (a case-sensitive folder can hold
    /// both `a` and `A`), else differing only in case, as Windows compares names.
    pub fn find_child(&self, parent: u32, name: &[u8]) -> Option<u32> {
        let mut found = None;
        for c in self.children(parent) {
            let n = self.name(c);
            if n == name {
                return Some(c);
            }
            if found.is_none() && eq_name(n, name) {
                found = Some(c);
            }
        }
        found
    }

    /// Appends `e`'s full path (`C:\Users\x`).
    pub fn path_into(&self, e: u32, out: &mut Vec<u8>) {
        let mut chain = [NONE; 64];
        let mut n = 0;
        let mut x = e;
        let mut deep = Vec::new();
        while x != NONE {
            if n < chain.len() {
                chain[n] = x;
                n += 1;
            } else {
                deep.push(x);
            }
            x = self.parent[x as usize];
        }
        let mut first = true;
        for &y in deep.iter().rev().chain(chain[..n].iter().rev()) {
            if !first {
                out.push(b'\\');
            }
            first = false;
            out.extend_from_slice(self.name(y));
        }
    }

    pub fn path(&self, e: u32) -> String {
        let mut v = Vec::with_capacity(128);
        self.path_into(e, &mut v);
        wtf8_lossy(&v)
    }

    /// The folder holding `e` (empty for a root).
    pub fn parent_path(&self, e: u32) -> String {
        match self.parent[e as usize] {
            NONE => String::new(),
            p => self.path(p),
        }
    }

    /// Number of folders above `e` in the index (0 for a root), and its root's entry.
    pub fn depth(&self, e: u32) -> (u32, u32) {
        let (mut d, mut x) = (0, e);
        loop {
            match self.parent[x as usize] {
                NONE => return (d, x),
                p => x = p,
            }
            d += 1;
        }
    }

    /// The root whose entry is `e`'s top ancestor.
    pub fn root_of(&self, mut e: u32) -> Option<&Root> {
        while self.parent[e as usize] != NONE {
            e = self.parent[e as usize];
        }
        self.roots.iter().find(|r| r.entry == e)
    }

    /// The live entry at a full path, case-insensitively (`C:\Users`, `D:`).
    pub fn lookup(&self, path: &str) -> Option<u32> {
        let path = path.trim_end_matches(['\\', '/']);
        // Longest root first: a folder root (E:\Photos) wins over its volume (E:).
        let mut best: Option<(&Root, usize)> = None;
        for r in &self.roots {
            // Bytes: `path` may have a non-ASCII character across the root's length.
            let (rp, pb) = (r.path.as_bytes(), path.as_bytes());
            if pb.len() >= rp.len()
                && pb[..rp.len()].eq_ignore_ascii_case(rp)
                && (pb.len() == rp.len() || matches!(pb[rp.len()], b'\\' | b'/'))
                && best.is_none_or(|(_, l)| rp.len() > l)
                && self.alive.get(r.entry as usize)
            {
                best = Some((r, rp.len()));
            }
        }
        let (root, l) = best?;
        let mut e = root.entry;
        for part in path[l..].split(['\\', '/']).filter(|p| !p.is_empty()) {
            e = self.find_child(e, part.as_bytes())?;
        }
        Some(e)
    }

    /// Adds a root entry (a volume `C:`, a pool `D:` or a folder `E:\Photos`).
    pub fn add_root(&mut self, path: &str, meta: Meta) -> u32 {
        let e = self.push_raw(NONE, path.as_bytes(), Meta { attr: meta.attr | ATTR_DIR, ..meta });
        self.roots.push(Root { entry: e, path: path.to_string(), ..Default::default() });
        e
    }

    /// Is a [`Index::compacted`] copy worth making: is over a tenth dead, or a twentieth new since the last?
    pub fn wasteful(&self) -> bool {
        let n = self.len();
        self.live + n / 10 < n || self.names.base() + n / 20 + 4096 < n
    }

    /// [`Index::compacted`] in place.
    pub fn compact(&mut self) {
        *self = self.compacted();
    }

    /// A copy without the dead entries, the rest laid out as a base, with every id new: results from before are void
    /// (another `epoch`). It carries over each sort order that is clean.
    pub fn compacted(&self) -> Index {
        let order = sort::path_order(self);
        let n = order.len();
        // Old id to new id.
        let mut map = vec![NONE; self.len()];
        order.iter().zip(0..).for_each(|(&old, new)| map[old as usize] = new);
        fn column<T: Copy>(order: &[u32], of: &[T]) -> Vec<T> {
            let mut v = Vec::with_capacity(order.len() + room(order.len()));
            v.extend(order.iter().map(|&e| of[e as usize]));
            v
        }
        let mut parent = column(&order, &self.parent);
        parent.iter_mut().filter(|p| **p != NONE).for_each(|p| *p = map[*p as usize]);
        let attr_ix = column(&order, &self.attr_ix);
        let moved = |e: u32| map[e as usize];
        // By name, for the names (and their order): the order there is with what came since put in its place.
        let by_name = sort::fold(self, sort::SortKey::Name).unwrap_or_else(|| sort::build(self, &[sort::SortKey::Name]).remove(0).1);
        let mut by_name: Vec<(u32, u32)> = by_name.ids.iter().map(|e| (moved(e), e)).filter(|e| e.0 != NONE).collect();
        let names = Names::laid_out(&mut by_name, |old| self.name(old));
        drop(by_name);
        let mut roots: Vec<Root> = self.roots.iter().filter(|r| self.is_alive(r.entry)).map(|r| Root { entry: moved(r.entry), ..r.clone() }).collect();
        roots.sort_by_key(|r| r.entry);
        let mut out = Index {
            kids: Kids::laid_out(&parent).expect("laid out depth first"),
            sizes: column(&order, &self.sizes),
            big: self.big.iter().filter(|b| moved(*b.0) != NONE).map(|(&e, &v)| (moved(e), v)).collect(),
            mtime: column(&order, &self.mtime),
            ctime: column(&order, &self.ctime),
            attr_ix,
            attr_sets: self.attr_sets.clone(),
            attr_find: self.attr_find.clone(),
            attr_odd: self.attr_odd.iter().filter(|a| moved(*a.0) != NONE).map(|(&e, &v)| (moved(e), v)).collect(),
            alive: Bits::ones(n),
            live: n,
            sorts: Sorts::laid_out(&names),
            changes: self.changes + 1,
            epoch: self.epoch + 1,
            names,
            parent,
            roots,
        };
        // The other orders stay sorted under the new numbers (but for ties, which go by id), if they are clean; one with
        // new or changed entries is built again.
        for key in [sort::SortKey::Size, sort::SortKey::Mtime] {
            if let Some(o) = self.sorts.get(key).filter(|o| o.upto as usize == self.len() && !o.stale.any()) {
                let mut ids: Vec<u32> = o.ids.iter().map(moved).filter(|&e| e != NONE).collect();
                sort::fix_ties(&out, &mut ids, key);
                out.sorts.install(vec![(key, sort::Order::new(ids, n))]);
            }
        }
        out
    }
}

/// ASCII case-insensitive equality (non-ASCII is compared exactly, as [`cmp_name`] orders it).
pub fn eq_fold(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y))
}

/// Equality of names as Windows sees it: without case, in any script.
fn eq_name(a: &[u8], b: &[u8]) -> bool {
    eq_fold(a, b) || (!a.is_ascii() && !b.is_ascii() && wtf8_lossy(a).to_lowercase() == wtf8_lossy(b).to_lowercase())
}

/// Name order: case-insensitive, then exact bytes, so equal names still have a fixed order.
pub fn cmp_name(a: &[u8], b: &[u8]) -> Ordering {
    cmp_nocase(a, b).then_with(|| a.cmp(b))
}

/// [`cmp_name`] with names that only differ in case as equals.
pub fn cmp_nocase(a: &[u8], b: &[u8]) -> Ordering {
    let n = a.len().min(b.len());
    for i in 0..n {
        let (x, y) = (a[i].to_ascii_lowercase(), b[i].to_ascii_lowercase());
        if x != y {
            return x.cmp(&y);
        }
    }
    a.len().cmp(&b.len())
}

/// UTF-16 (possibly with unpaired surrogates) to WTF-8, appended. A newline becomes U+FFFD: Linux can put one in a
/// name on an NTFS drive, and it would split the name in two in the names buffer.
pub fn push_wtf8(out: &mut Vec<u8>, wide: &[u16]) {
    let mut i = 0;
    while i < wide.len() {
        let mut c = wide[i] as u32;
        i += 1;
        if c == b'\n' as u32 {
            c = 0xFFFD;
        }
        if c < 0x80 {
            out.push(c as u8);
            continue;
        }
        let cp = if (0xD800..0xDC00).contains(&c) && i < wide.len() && (0xDC00..0xE000).contains(&(wide[i] as u32)) {
            let lo = wide[i] as u32;
            i += 1;
            0x10000 + ((c - 0xD800) << 10) + (lo - 0xDC00)
        } else {
            c
        };
        match cp {
            0..=0x7FF => out.extend_from_slice(&[0xC0 | (cp >> 6) as u8, 0x80 | (cp & 0x3F) as u8]),
            0x800..=0xFFFF => out.extend_from_slice(&[
                0xE0 | (cp >> 12) as u8,
                0x80 | ((cp >> 6) & 0x3F) as u8,
                0x80 | (cp & 0x3F) as u8,
            ]),
            _ => out.extend_from_slice(&[
                0xF0 | (cp >> 18) as u8,
                0x80 | ((cp >> 12) & 0x3F) as u8,
                0x80 | ((cp >> 6) & 0x3F) as u8,
                0x80 | (cp & 0x3F) as u8,
            ]),
        }
    }
}

/// The first character of WTF-8 text (which isn't empty), and its length in bytes.
pub fn decode(b: &[u8]) -> (u32, usize) {
    let low = |i: usize| b[i] as u32 & 0x3F;
    match b[0] as u32 {
        c @ 0..0x80 => (c, 1),
        c if c >> 5 == 0b110 && b.len() > 1 => ((c & 0x1F) << 6 | low(1), 2),
        c if c >> 4 == 0b1110 && b.len() > 2 => ((c & 0x0F) << 12 | low(1) << 6 | low(2), 3),
        c if c >> 3 == 0b11110 && b.len() > 3 => ((c & 0x07) << 18 | low(1) << 12 | low(2) << 6 | low(3), 4),
        _ => (0xFFFD, 1),
    }
}

/// WTF-8 to UTF-16 (inverse of [`push_wtf8`]); with `nul`, NUL-terminated.
pub fn wtf8_to_wide(bytes: &[u8], nul: bool) -> Vec<u16> {
    let mut out = Vec::with_capacity(bytes.len() + 1);
    let mut i = 0;
    while i < bytes.len() {
        let (cp, n) = decode(&bytes[i..]);
        i += n;
        if cp >= 0x10000 {
            let c = cp - 0x10000;
            out.push(0xD800 + (c >> 10) as u16);
            out.push(0xDC00 + (c & 0x3FF) as u16);
        } else {
            out.push(cp as u16);
        }
    }
    if nul {
        out.push(0);
    }
    out
}

/// For display: WTF-8 to a String (an unpaired surrogate, which no real name should have, shows as U+FFFD).
pub fn wtf8_lossy(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => String::from_utf16_lossy(&wtf8_to_wide(bytes, false)),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A file of this size, dated this many seconds after 1970.
    pub fn meta_file(size: u64, date: u64) -> Meta {
        let t = filetime(date as u32);
        Meta { size, mtime: t, ctime: t, attr: 0x20 }
    }

    pub fn meta_dir() -> Meta {
        Meta { size: 0, mtime: 1, ctime: 1, attr: ATTR_DIR }
    }

    /// C:\Windows\System32\notepad.exe, C:\Windows\win.ini, C:\Users\a.TXT, D:\Music\song.mp3
    pub fn sample() -> Index {
        let mut x = Index::new();
        let c = x.add_root("C:", meta_dir());
        let win = x.push(c, b"Windows", meta_dir());
        let sys = x.push(win, b"System32", meta_dir());
        x.push(sys, b"notepad.exe", meta_file(200, 5));
        x.push(win, b"win.ini", meta_file(10, 3));
        let users = x.push(c, b"Users", meta_dir());
        x.push(users, b"a.TXT", meta_file(1000, 9));
        let d = x.add_root("D:", meta_dir());
        let music = x.push(d, b"Music", meta_dir());
        x.push(music, b"song.mp3", meta_file(5_000_000, 7));
        x
    }

    #[test]
    fn paths_sizes_lookup() {
        let mut x = sample();
        let np = x.lookup(r"c:\windows\SYSTEM32\Notepad.exe").unwrap();
        assert_eq!(x.path(np), r"C:\Windows\System32\notepad.exe");
        assert_eq!(x.size(x.lookup("C:").unwrap()), 1210);
        assert_eq!(x.size(x.lookup(r"C:\Windows").unwrap()), 210);
        x.set_meta(np, meta_file(300, 6));
        assert_eq!(x.size(x.lookup(r"C:\Windows").unwrap()), 310);
        let win = x.lookup(r"C:\Windows").unwrap();
        x.kill(win);
        assert_eq!(x.size(x.lookup("C:").unwrap()), 1000);
        assert!(x.lookup(r"C:\Windows").is_none());
        assert_eq!(x.live, 6);

        x.compact();
        assert_eq!(x.len(), 6);
        let names: Vec<String> = (0..x.len() as u32).map(|e| x.path(e)).collect();
        assert_eq!(names, vec!["C:", r"C:\Users", r"C:\Users\a.TXT", "D:", r"D:\Music", r"D:\Music\song.mp3"]);
        assert_eq!(x.size(0), 1000);
        assert_eq!(x.children(0).collect::<Vec<_>>(), vec![1]);
    }

    #[test]
    fn lookups_by_path_in_any_script() {
        let mut x = Index::new();
        let c = x.add_root("C:", meta_dir());
        let nas = x.add_root(r"\\nas\media", meta_dir());
        let u = x.push(c, "J\u{fc}rgen".as_bytes(), meta_dir());
        let m = x.push(c, "M\u{fa}sica".as_bytes(), meta_dir());
        let f = x.push(nas, b"movies", meta_dir());
        // "\\\\nas\\media" is 11 bytes: the 12th of this path is inside a character.
        assert_eq!(x.lookup("C:\\Users\\J\u{fc}rgen"), None);
        assert_eq!(x.lookup("C:\\J\u{fc}rgen"), Some(u));
        assert_eq!(x.lookup("c:/j\u{dc}RGEN"), Some(u));
        assert_eq!(x.lookup("M\u{fa}sica"), None);
        assert_eq!(x.lookup("C:\\m\u{da}sica"), Some(m));
        assert_eq!(x.lookup(r"\\NAS\Media\Movies"), Some(f));
        // A case-sensitive folder (WSL): the spelling given wins.
        let (big, small) = (x.push(u, b"A", meta_dir()), x.push(u, b"a", meta_dir()));
        assert_eq!((x.find_child(u, b"A"), x.find_child(u, b"a")), (Some(big), Some(small)));
        // A newline in a name (made on Linux) can't split it in two.
        let mut name = Vec::new();
        push_wtf8(&mut name, &[0x61, 0x0A, 0x62]);
        assert_eq!(name, "a\u{fffd}b".as_bytes());
    }

    #[test]
    fn many_children_removed_at_once() {
        let mut x = Index::new();
        let c = x.add_root("C:", meta_dir());
        let d = x.push(c, b"many", meta_dir());
        let files: Vec<u32> = (0..300u64).map(|i| x.push(d, format!("f{i}").as_bytes(), meta_file(i, 1))).collect();
        let sub = x.push(d, b"sub", meta_dir());
        let deep = x.push(sub, b"deep.txt", meta_file(50, 1));
        // Every third, the subfolder and a file in it: in one pass over the folder's list, and only once.
        let gone: Vec<u32> = files.iter().copied().step_by(3).chain([sub, deep]).collect();
        x.kill_all(&gone);
        let left: Vec<u32> = files.iter().copied().filter(|e| !gone.contains(e)).collect();
        let mut now: Vec<u32> = x.children(d).collect();
        now.sort_unstable();
        assert_eq!(now, left);
        assert_eq!(x.live, 2 + left.len());
        let total: u64 = left.iter().map(|&e| x.size(e)).sum();
        assert_eq!((x.size(d), x.size(c)), (total, total));
        x.kill_all(&gone); // again: nothing more happens
        assert_eq!((x.live, x.size(c)), (2 + left.len(), total));
        // Counted, in a base and after it.
        for _ in 0..2 {
            for e in x.alive.iter().map(|e| e as u32) {
                assert_eq!(x.count_below(e), x.below(e).len() - 1, "{}", x.path(e));
            }
            x.compact();
            let d = x.lookup(r"C:\many").unwrap();
            let sub = x.push(d, b"later", meta_dir());
            x.push(sub, b"file", meta_file(1, 1));
        }
    }

    #[test]
    fn a_drive_read_apart_joins_the_index() {
        let mut x = sample();
        let mut part = Index::new();
        let e = part.add_root("H:", meta_dir());
        let photos = part.push(e, b"Photos", meta_dir());
        part.push(photos, b"a.jpg", Meta { attr: 0x2021, ..meta_file(6 << 30, 1_700_000_000) });
        part.push(photos, b"b.jpg", meta_file(7, 5));
        let (want, live) = (part.path(photos + 1), part.live);
        x.append(part);
        let a = x.lookup(r"H:\Photos\a.jpg").unwrap();
        assert_eq!(x.path(a), want);
        assert_eq!((x.size(a), x.attr(a), x.mtime[a as usize]), (6 << 30, 0x2021, 1_700_000_000));
        assert_eq!(x.size(x.lookup("H:").unwrap()), (6 << 30) + 7);
        assert_eq!(x.live, 10 + live);
        assert_eq!(x.names.len(), x.len());
        // Read again: the old copy is buried, the new one joins, and a compacted index has one of each.
        let old = x.below(x.lookup("H:").unwrap());
        assert_eq!(old.len(), 4);
        x.bury(&old);
        x.roots.retain(|r| r.path != "H:");
        let mut part = Index::new();
        let e = part.add_root("H:", meta_dir());
        part.push(e, b"new.txt", meta_file(1, 1));
        x.append(part);
        assert!(x.lookup(r"H:\Photos").is_none());
        // C: and D: were added first, then H: twice: a compacted index has the roots in path order, and no room for
        // what it dropped.
        let dropped = x.push(0, &vec![b'x'; 10 << 20], meta_file(1, 1));
        x.kill(dropped);
        x.compact();
        assert!(x.names.uniq.bytes.capacity() < 1 << 20, "{}", x.names.uniq.bytes.capacity());
        let order: Vec<&str> = x.roots.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(order, ["C:", "D:", "H:"]);
        let paths: Vec<String> = (0..x.len() as u32).map(|e| x.path(e)).collect();
        assert!(paths.is_sorted_by(|a, b| a.to_lowercase().replace('\\', "\u{1}") <= b.to_lowercase().replace('\\', "\u{1}")), "{paths:?}");
    }

    #[test]
    fn sizes_from_4_gib_and_folder_totals() {
        const G: u64 = 1 << 30;
        let mut x = Index::new();
        let c = x.add_root("C:", meta_dir());
        let d = x.push(c, b"Disks", meta_dir());
        let vm = x.push(d, b"vm.vhdx", meta_file(6 * G, 1));
        let edge = x.push(d, b"edge.bin", meta_file(u32::MAX as u64, 1));
        x.push(d, b"three.bin", meta_file(3 * G, 1));
        assert_eq!((x.size(vm), x.size(edge)), (6 * G, u32::MAX as u64));
        assert_eq!(x.size(d), 9 * G + u32::MAX as u64);
        assert_eq!(x.size(c), x.size(d));
        // Below 4 GiB again, for the file and the folders above it.
        x.set_meta(vm, meta_file(5, 1));
        x.kill(edge);
        assert_eq!((x.size(vm), x.size(d), x.size(c)), (5, 3 * G + 5, 3 * G + 5));
        x.compact();
        assert!(x.big.is_empty());
        assert_eq!(x.size(x.lookup(r"C:\Disks").unwrap()), 3 * G + 5);
        x.finish_folder_sizes();
        assert_eq!(x.size(0), 3 * G + 5);
    }

    #[test]
    fn dates_to_the_second() {
        let ft = EPOCH + 1_700_000_000 * 10_000_000;
        assert_eq!(secs(ft + 9_999_999), 1_700_000_000);
        assert_eq!(filetime(secs(ft + 9_999_999)), ft);
        assert_eq!((secs(0), secs(EPOCH - 1), filetime(0)), (0, 0, 0)); // no date
        assert_eq!(secs(u64::MAX), u32::MAX);
        for t in [0, 1, EPOCH - 1, EPOCH, EPOCH + 1, EPOCH + 10_000_000, EPOCH + 10_000_001, ft, ft + 1, ft - 1, u64::MAX] {
            let from = secs_from(t);
            assert!(from > u32::MAX as u64 || filetime(from as u32) >= t, "{t}");
            assert!(from == 0 || filetime((from - 1).min(u32::MAX as u64) as u32) < t, "{t}");
        }
        let mut x = sample();
        let np = x.lookup(r"C:\Windows\System32\notepad.exe").unwrap();
        x.set_meta(np, Meta { mtime: ft + 5, ctime: ft, ..meta_file(200, 0) });
        let m = x.meta(np);
        assert_eq!((m.mtime, m.ctime), (ft, ft));
    }

    #[test]
    fn more_attribute_sets_than_fit_a_byte() {
        let mut x = Index::new();
        let c = x.add_root("C:", meta_dir());
        let want: Vec<(String, u32)> = (0..300u32).map(|i| (format!("f{i:03}"), 0x20 | i << 12)).collect();
        for (name, attr) in &want {
            x.push(c, name.as_bytes(), Meta { attr: *attr, ..meta_file(1, 1) });
        }
        assert!(!x.attr_odd.is_empty());
        let check = |x: &Index, want: &[(String, u32)]| {
            for (name, attr) in want {
                assert_eq!(x.attr(x.lookup(&format!(r"C:\{name}")).unwrap()), *attr, "{name}");
            }
        };
        check(&x, &want);
        // An entry kept apart gets one of the common sets: it leaves the map.
        let odd = *x.attr_odd.keys().next().unwrap();
        let name = String::from_utf8(x.name(odd).to_vec()).unwrap();
        x.set_meta(odd, Meta { attr: 0x20, ..meta_file(1, 1) });
        assert!(!x.attr_odd.contains_key(&odd));
        let want: Vec<(String, u32)> = want.into_iter().map(|(n, a)| if n == name { (n, 0x20) } else { (n, a) }).collect();
        check(&x, &want);
        x.compact();
        check(&x, &want);
    }

    #[test]
    fn wtf8_round_trip() {
        let wide: Vec<u16> = "a\u{e9}\u{1F600}z".encode_utf16().chain([0xD800u16, 0x41]).collect();
        let mut v = Vec::new();
        push_wtf8(&mut v, &wide);
        assert_eq!(wtf8_to_wide(&v, false), wide);
        assert_eq!(&v[..7], "a\u{e9}\u{1F600}".as_bytes());
    }

    #[test]
    fn name_order() {
        assert_eq!(cmp_name(b"abc", b"ABD"), Ordering::Less);
        assert_eq!(cmp_name(b"B", b"a"), Ordering::Greater);
        assert_eq!(cmp_name(b"a", b"ab"), Ordering::Less);
        assert_ne!(cmp_name(b"A", b"a"), Ordering::Equal);
    }
}
