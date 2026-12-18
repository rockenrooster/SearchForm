//! The index: every file and folder of the indexed roots, held as columns (an entry is an index into each).
//!
//! - Names live in one buffer, `\n` name `\n` name ... `\n` (WTF-8, so every Windows name round-trips). A search
//!   runs one SIMD scan over all of it instead of one call per name; `\n` never occurs in a Windows name, so it
//!   anchors "starts with" / "ends with" / whole-name searches too.
//! - Entries are only appended. A new or renamed file is a new entry and a deleted one is cleared from `alive`,
//!   so name offsets grow with the id and a parent's id is always lower than its children's.
//! - Folders carry the total size of everything below them (folder sizes, kept as files change).
//! - `compact` (before saving) drops dead entries and lays the rest out in path order again.

pub mod bits;
pub mod sort;
pub mod store;

use std::cmp::Ordering;

pub use bits::Bits;
pub use sort::Sorts;

pub const NONE: u32 = u32::MAX;
pub const ATTR_READONLY: u32 = 0x1;
pub const ATTR_HIDDEN: u32 = 0x2;
pub const ATTR_SYSTEM: u32 = 0x4;
pub const ATTR_DIR: u32 = 0x10;
pub const ATTR_REPARSE: u32 = 0x400;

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
}

#[derive(Default)]
pub struct Index {
    pub names: Vec<u8>,
    pub name_off: Vec<u32>,
    pub parent: Vec<u32>,
    pub first_child: Vec<u32>,
    pub next_sibling: Vec<u32>,
    pub size: Vec<u64>,
    pub mtime: Vec<u64>,
    pub ctime: Vec<u64>,
    pub attr: Vec<u32>,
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
        Index { names: vec![b'\n'], ..Default::default() }
    }

    pub fn len(&self) -> usize {
        self.parent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.parent.is_empty()
    }

    /// Start of entry `e`'s name; for `e == len()`, the end of the buffer (where a next name would start).
    #[inline]
    pub fn off(&self, e: usize) -> usize {
        if e < self.name_off.len() { self.name_off[e] as usize } else { self.names.len() }
    }

    #[inline]
    pub fn name(&self, e: u32) -> &[u8] {
        let e = e as usize;
        &self.names[self.off(e)..self.off(e + 1) - 1]
    }

    #[inline]
    pub fn is_dir(&self, e: u32) -> bool {
        self.attr[e as usize] & ATTR_DIR != 0
    }

    #[inline]
    pub fn is_alive(&self, e: u32) -> bool {
        self.alive.get(e as usize)
    }

    pub fn meta(&self, e: u32) -> Meta {
        let i = e as usize;
        Meta { size: self.size[i], mtime: self.mtime[i], ctime: self.ctime[i], attr: self.attr[i] }
    }

    /// The entry whose name holds byte `pos` of `names` (a `\n` belongs to the name after it).
    pub fn entry_at(&self, pos: usize) -> u32 {
        (self.name_off.partition_point(|&o| o as usize <= pos) as u32).saturating_sub(1)
    }

    /// Room for more entries without letting every column double at once: after a load the columns are exactly
    /// full, and doubling them all would commit hundreds of megabytes for a handful of new files.
    fn grow(&mut self, names: usize) {
        let n = self.parent.len();
        if self.parent.capacity() == n {
            let more = (n / 32).max(4096);
            self.name_off.reserve_exact(more);
            self.parent.reserve_exact(more);
            self.first_child.reserve_exact(more);
            self.next_sibling.reserve_exact(more);
            self.attr.reserve_exact(more);
            self.size.reserve_exact(more);
            self.mtime.reserve_exact(more);
            self.ctime.reserve_exact(more);
        }
        if self.names.capacity() - self.names.len() < names {
            self.names.reserve_exact((self.names.len() / 32).max(names).max(1 << 16));
        }
    }

    /// Appends an entry without updating folder sizes (bulk builds call [`Index::finish_folder_sizes`]).
    pub fn push_raw(&mut self, parent: u32, name: &[u8], meta: Meta) -> u32 {
        debug_assert!(!name.contains(&b'\n'));
        self.grow(name.len() + 1);
        let e = self.parent.len() as u32;
        self.name_off.push(self.names.len() as u32);
        self.names.extend_from_slice(name);
        self.names.push(b'\n');
        self.parent.push(parent);
        self.first_child.push(NONE);
        self.next_sibling.push(NONE);
        self.size.push(if meta.attr & ATTR_DIR != 0 { 0 } else { meta.size });
        self.mtime.push(meta.mtime);
        self.ctime.push(meta.ctime);
        self.attr.push(meta.attr);
        self.alive.resize(e as usize + 1);
        self.alive.set(e as usize);
        self.live += 1;
        if parent != NONE {
            let p = parent as usize;
            self.next_sibling[e as usize] = self.first_child[p];
            self.first_child[p] = e;
        }
        self.changes += 1;
        e
    }

    /// Appends an entry and adds a file's size to the folders above it.
    pub fn push(&mut self, parent: u32, name: &[u8], meta: Meta) -> u32 {
        let e = self.push_raw(parent, name, meta);
        let s = self.size[e as usize];
        if s != 0 {
            self.add_to_ancestors(parent, s as i64);
        }
        e
    }

    /// Folder sizes from scratch (children always come after their parent).
    pub fn finish_folder_sizes(&mut self) {
        for e in 0..self.len() {
            if self.attr[e] & ATTR_DIR != 0 {
                self.size[e] = 0;
            }
        }
        for e in (0..self.len()).rev() {
            let p = self.parent[e];
            if p != NONE && self.alive.get(e) {
                self.size[p as usize] += self.size[e];
            }
        }
    }

    fn add_to_ancestors(&mut self, mut p: u32, delta: i64) {
        while p != NONE {
            let i = p as usize;
            self.size[i] = (self.size[i] as i64 + delta).max(0) as u64;
            self.sorts.touch_size(i);
            p = self.parent[i];
        }
    }

    /// New size, times and attributes for an existing entry.
    pub fn set_meta(&mut self, e: u32, meta: Meta) {
        let i = e as usize;
        let dir = self.attr[i] & ATTR_DIR != 0;
        if !dir && self.size[i] != meta.size {
            let delta = meta.size as i64 - self.size[i] as i64;
            self.size[i] = meta.size;
            self.sorts.touch_size(i);
            self.add_to_ancestors(self.parent[i], delta);
        }
        if self.mtime[i] != meta.mtime {
            self.mtime[i] = meta.mtime;
            self.sorts.touch_mtime(i);
        }
        self.ctime[i] = meta.ctime;
        // A folder stays a folder: a type change arrives as a delete and a create.
        self.attr[i] = (meta.attr & !ATTR_DIR) | (self.attr[i] & ATTR_DIR);
        self.changes += 1;
    }

    /// Removes `e` and everything below it.
    pub fn kill(&mut self, e: u32) {
        if !self.alive.get(e as usize) {
            return;
        }
        let p = self.parent[e as usize];
        if p != NONE {
            // Unlink from the parent's child list.
            let pi = p as usize;
            if self.first_child[pi] == e {
                self.first_child[pi] = self.next_sibling[e as usize];
            } else {
                let mut c = self.first_child[pi];
                while c != NONE {
                    let next = self.next_sibling[c as usize];
                    if next == e {
                        self.next_sibling[c as usize] = self.next_sibling[e as usize];
                        break;
                    }
                    c = next;
                }
            }
            let s = self.size[e as usize];
            if s != 0 {
                self.add_to_ancestors(p, -(s as i64));
            }
        }
        let mut stack = vec![e];
        while let Some(x) = stack.pop() {
            let xi = x as usize;
            if self.alive.get(xi) {
                self.alive.clear(xi);
                self.live -= 1;
            }
            let mut c = self.first_child[xi];
            while c != NONE {
                stack.push(c);
                c = self.next_sibling[c as usize];
            }
        }
        self.changes += 1;
    }

    pub fn children(&self, e: u32) -> impl Iterator<Item = u32> + '_ {
        let mut c = self.first_child[e as usize];
        std::iter::from_fn(move || {
            if c == NONE {
                return None;
            }
            let r = c;
            c = self.next_sibling[c as usize];
            Some(r)
        })
    }

    /// The child of `parent` with this name (case-insensitive, as Windows compares names).
    pub fn find_child(&self, parent: u32, name: &[u8]) -> Option<u32> {
        self.children(parent).find(|&c| eq_fold(self.name(c), name))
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

    /// Number of folders above `e` (0 for a root).
    pub fn depth(&self, e: u32) -> u32 {
        let mut d = 0;
        let mut x = self.parent[e as usize];
        while x != NONE {
            d += 1;
            x = self.parent[x as usize];
        }
        d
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
            let rp = r.path.as_str();
            if path.len() >= rp.len()
                && path[..rp.len()].eq_ignore_ascii_case(rp)
                && (path.len() == rp.len() || matches!(path.as_bytes()[rp.len()], b'\\' | b'/'))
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
        self.roots.push(Root { entry: e, path: path.to_string(), sources: Vec::new(), pool: false });
        e
    }

    /// Drops dead entries and lays the rest out in path order (each folder's children by name), renumbering every
    /// id. Results held elsewhere must be thrown away afterwards.
    pub fn compact(&mut self) {
        let mut out = Index::new();
        out.names.reserve(self.names.len());
        let n = self.live;
        for v in [&mut out.name_off, &mut out.parent, &mut out.first_child, &mut out.next_sibling, &mut out.attr] {
            v.reserve(n);
        }
        for v in [&mut out.size, &mut out.mtime, &mut out.ctime] {
            v.reserve(n);
        }
        let mut roots = std::mem::take(&mut self.roots);
        roots.retain(|r| self.alive.get(r.entry as usize));
        // Old id to new id, to carry the sort orders over (their order doesn't change, only the numbers).
        let mut map = vec![NONE; self.len()];
        let mut kids: Vec<u32> = Vec::new();
        for root in &mut roots {
            // Depth-first, children sorted by name; the stack holds (old id, new parent).
            let mut stack = vec![(root.entry, NONE)];
            while let Some((old, new_parent)) = stack.pop() {
                let o = old as usize;
                let e = out.push_raw(new_parent, self.name(old), self.meta(old));
                map[o] = e;
                out.size[e as usize] = self.size[o];
                if new_parent == NONE {
                    root.entry = e;
                }
                kids.clear();
                kids.extend(self.children(old));
                // Reverse name order onto the stack, so the smallest name is pushed (and numbered) next.
                kids.sort_unstable_by(|&a, &b| cmp_name(self.name(b), self.name(a)));
                stack.extend(kids.iter().map(|&k| (k, e)));
            }
        }
        // push_raw prepends to child lists, which left each list in reverse path order: rebuild them in order.
        out.first_child.fill(NONE);
        out.next_sibling.fill(NONE);
        for e in (0..out.len()).rev() {
            let p = out.parent[e];
            if p != NONE {
                out.next_sibling[e] = out.first_child[p as usize];
                out.first_child[p as usize] = e as u32;
            }
        }
        out.roots = roots;
        out.changes = self.changes + 1;
        out.epoch = self.epoch + 1;
        let n = out.len();
        let mut kept = Vec::new();
        for key in [sort::SortKey::Name, sort::SortKey::Size, sort::SortKey::Mtime] {
            // A clean order stays sorted under the new numbers (but for ties, which go by id); one with new or
            // changed entries is built again.
            if let Some(o) = self.sorts.get(key).filter(|o| o.upto as usize == self.len() && !o.stale.any()) {
                let mut ids: Vec<u32> = o.ids.iter().map(|&e| map[e as usize]).filter(|&e| e != NONE).collect();
                sort::fix_ties(&out, &mut ids, key);
                kept.push((key, sort::Order { ids: std::sync::Arc::new(ids), upto: n as u32, stale: Bits::new(n) }));
            }
        }
        out.sorts = Sorts::path_ordered(n);
        out.sorts.install(kept);
        *self = out;
    }
}

/// ASCII case-insensitive equality (Windows compares names case-insensitively; non-ASCII is compared exactly).
pub fn eq_fold(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y))
}

/// Name order: case-insensitive, then exact bytes, so equal names still have a fixed order.
pub fn cmp_name(a: &[u8], b: &[u8]) -> Ordering {
    let n = a.len().min(b.len());
    for i in 0..n {
        let (x, y) = (a[i].to_ascii_lowercase(), b[i].to_ascii_lowercase());
        if x != y {
            return x.cmp(&y);
        }
    }
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// UTF-16 (possibly with unpaired surrogates) to WTF-8, appended.
pub fn push_wtf8(out: &mut Vec<u8>, wide: &[u16]) {
    let mut i = 0;
    while i < wide.len() {
        let c = wide[i] as u32;
        i += 1;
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

/// WTF-8 to UTF-16 (inverse of [`push_wtf8`]); with `nul`, NUL-terminated.
pub fn wtf8_to_wide(bytes: &[u8], nul: bool) -> Vec<u16> {
    let mut out = Vec::with_capacity(bytes.len() + 1);
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i] as u32;
        let (cp, n) = if b < 0x80 {
            (b, 1)
        } else if b >> 5 == 0b110 && i + 1 < bytes.len() {
            (((b & 0x1F) << 6) | (bytes[i + 1] as u32 & 0x3F), 2)
        } else if b >> 4 == 0b1110 && i + 2 < bytes.len() {
            (((b & 0x0F) << 12) | ((bytes[i + 1] as u32 & 0x3F) << 6) | (bytes[i + 2] as u32 & 0x3F), 3)
        } else if b >> 3 == 0b11110 && i + 3 < bytes.len() {
            (
                ((b & 0x07) << 18)
                    | ((bytes[i + 1] as u32 & 0x3F) << 12)
                    | ((bytes[i + 2] as u32 & 0x3F) << 6)
                    | (bytes[i + 3] as u32 & 0x3F),
                4,
            )
        } else {
            (0xFFFD, 1)
        };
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

    pub fn meta_file(size: u64, mtime: u64) -> Meta {
        Meta { size, mtime, ctime: mtime, attr: 0x20 }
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
        assert_eq!(x.size[x.lookup("C:").unwrap() as usize], 1210);
        assert_eq!(x.size[x.lookup(r"C:\Windows").unwrap() as usize], 210);
        x.set_meta(np, meta_file(300, 6));
        assert_eq!(x.size[x.lookup(r"C:\Windows").unwrap() as usize], 310);
        let win = x.lookup(r"C:\Windows").unwrap();
        x.kill(win);
        assert_eq!(x.size[x.lookup("C:").unwrap() as usize], 1000);
        assert!(x.lookup(r"C:\Windows").is_none());
        assert_eq!(x.live, 6);
        assert_eq!(x.entry_at(0), 0);
        assert_eq!(x.entry_at(x.name_off[3] as usize + 2), 3);

        x.compact();
        assert_eq!(x.len(), 6);
        let names: Vec<String> = (0..x.len() as u32).map(|e| x.path(e)).collect();
        assert_eq!(names, vec!["C:", r"C:\Users", r"C:\Users\a.TXT", "D:", r"D:\Music", r"D:\Music\song.mp3"]);
        assert_eq!(x.size[0], 1000);
        assert_eq!(x.children(0).collect::<Vec<_>>(), vec![1]);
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
