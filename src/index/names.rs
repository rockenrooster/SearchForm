//! The entries' names. The same ones come over and over (of 11.7 million entries on a PC full of projects, 3 million
//! had different names), so the names of the entries a compaction laid out, the base, are kept once each and in name
//! order. The names of entries added since, the tail, are kept as they come until the next compaction takes them in.
//! A search scans each different name once, and then marks the entries that have it.

use std::ops::Range;
use std::sync::Arc;

use rayon::prelude::*;

use super::letters::Plain;
use super::sort::Packed;
use super::{Bits, name_room, room};

/// Names one after another: `\n` name `\n` name ... `\n` (WTF-8, so every Windows name round-trips). One SIMD scan
/// runs over all of it instead of one call per name; `\n` never occurs in a Windows name, so it anchors "starts
/// with" / "ends with" / whole-name searches too.
pub struct List {
    pub bytes: Vec<u8>,
    /// Where each name starts.
    pub at: Vec<u32>,
    /// Those with letters that count as others, the way they are searched for.
    pub plain: Plain,
}

impl Default for List {
    fn default() -> List {
        List { bytes: vec![b'\n'], at: Vec::new(), plain: Plain::default() }
    }
}

impl List {
    pub fn len(&self) -> usize {
        self.at.len()
    }

    pub fn is_empty(&self) -> bool {
        self.at.is_empty()
    }

    /// Where name `i` starts; for `i == len()`, the end of the bytes (where a next one would start).
    #[inline]
    pub fn off(&self, i: usize) -> usize {
        self.at.get(i).map_or(self.bytes.len(), |&o| o as usize)
    }

    /// Name `i` with the `\n` before and after it.
    #[inline]
    pub fn hay(&self, i: usize) -> &[u8] {
        &self.bytes[self.off(i) - 1..self.off(i + 1)]
    }

    #[inline]
    pub fn get(&self, i: usize) -> &[u8] {
        &self.bytes[self.off(i)..self.off(i + 1) - 1]
    }

    pub fn push(&mut self, name: &[u8]) {
        debug_assert!(!name.contains(&b'\n'));
        self.plain.push(self.at.len() as u32, name);
        self.at.push(self.bytes.len() as u32);
        self.bytes.extend_from_slice(name);
        self.bytes.push(b'\n');
    }

    fn append(&mut self, part: &List) {
        self.plain.append(&part.plain, self.at.len() as u32);
        // The part's leading '\n' is this one's last.
        let shift = self.bytes.len() as u32 - 1;
        let (more, len) = (part.len(), self.bytes.len() + part.bytes.len());
        if self.bytes.capacity() < len {
            self.bytes.reserve_exact(part.bytes.len() + name_room(len));
        }
        if self.at.capacity() < self.at.len() + more {
            self.at.reserve_exact(more + room(self.at.len() + more));
        }
        self.bytes.extend_from_slice(&part.bytes[1..]);
        self.at.extend(part.at.iter().map(|&o| o + shift));
    }
}

#[derive(Default)]
pub struct Names {
    /// Every different name of the base, in name order ([`super::cmp_name`]).
    pub uniq: List,
    /// Which of those each entry of the base has.
    of: Packed,
    /// The base's entries by name, those with the same one by id: this is its Name order as well. Name `k`'s are at
    /// `first[k]..first[k + 1]`.
    by_name: Arc<Packed>,
    first: Vec<u32>,
    /// The names of the entries after the base.
    pub tail: List,
}

impl Names {
    pub fn len(&self) -> usize {
        self.of.len() + self.tail.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many entries the last compaction laid out.
    #[inline]
    pub fn base(&self) -> usize {
        self.of.len()
    }

    pub fn by_name(&self) -> &Arc<Packed> {
        &self.by_name
    }

    pub fn of(&self) -> &Packed {
        &self.of
    }

    /// The list entry `e`'s name is in, and its number there.
    #[inline]
    pub fn place(&self, e: usize) -> (&List, usize) {
        match e.checked_sub(self.of.len()) {
            None => (&self.uniq, self.of.get(e) as usize),
            Some(i) => (&self.tail, i),
        }
    }

    #[inline]
    pub fn get(&self, e: usize) -> &[u8] {
        let (list, i) = self.place(e);
        list.get(i)
    }

    pub fn push(&mut self, name: &[u8]) {
        self.tail.push(name);
    }

    /// Adds the names of entries that come after these; they must be a tail alone.
    pub fn append(&mut self, part: &Names) {
        assert_eq!(part.base(), 0, "only what was never compacted is added");
        self.tail.append(&part.tail);
    }

    /// The names of `by_name.len()` entries as a base. `by_name`: the entries in name order (those of one name in any
    /// order), each by its new number and the one `name` takes.
    pub fn laid_out<'a>(by_name: &mut [(u32, u32)], name: impl Fn(u32) -> &'a [u8]) -> Names {
        let n = by_name.len();
        let (mut uniq, mut first, mut of) = (List::default(), Vec::new(), vec![0u32; n]);
        let mut i = 0;
        while i < n {
            let this = name(by_name[i].1);
            let more = by_name[i..].iter().take_while(|e| name(e.1) == this).count();
            let run = &mut by_name[i..i + more];
            run.sort_unstable();
            run.iter().for_each(|e| of[e.0 as usize] = uniq.len() as u32);
            first.push(i as u32);
            uniq.push(this);
            i += more;
        }
        first.push(n as u32);
        uniq.bytes.shrink_to_fit();
        uniq.at.shrink_to_fit();
        let of = Packed::new(of.into_iter(), uniq.len());
        Names { uniq, of, by_name: Arc::new(Packed::new(by_name.iter().map(|e| e.0), n)), first, tail: List::default() }
    }

    /// From the index file: which name each entry of the base has tells which entries have each name. None if `of`
    /// names one there isn't.
    pub fn loaded(uniq: List, of: Packed, tail: List) -> Option<Names> {
        let n = of.len();
        let mut first = vec![0u32; uniq.len() + 1];
        let mut good = true;
        of.each(0..n, |k| match first.get_mut(k as usize + 1) {
            Some(c) => *c += 1,
            None => good = false,
        });
        if !good {
            return None;
        }
        for k in 0..uniq.len() {
            first[k + 1] += first[k];
        }
        // Each thread fills in the entries of its share of the names.
        let parts = rayon::current_num_threads().clamp(1, 8);
        let shares = shares(&first, n, parts);
        let mut by_name = vec![0u32; n];
        let (mut spare, mut slots) = (&mut by_name[..], Vec::with_capacity(parts));
        for names in shares {
            let (slot, rest) = spare.split_at_mut((first[names.end] - first[names.start]) as usize);
            slots.push((names, slot));
            spare = rest;
        }
        slots.into_par_iter().for_each(|(names, slot)| {
            let from = first[names.start];
            let mut next: Vec<u32> = first[names.clone()].iter().map(|f| f - from).collect();
            let mut e = 0;
            of.each(0..n, |k| {
                if let Some(at) = (k as usize).checked_sub(names.start).and_then(|i| next.get_mut(i)) {
                    slot[*at as usize] = e;
                    *at += 1;
                }
                e += 1;
            });
        });
        let by_name = Arc::new(Packed::new(by_name.into_iter(), n));
        Some(Names { uniq, of, by_name, first, tail })
    }

    /// The entries with a name that is marked: `uniq` has a mark per different name of the base, `tail` one per entry
    /// after it.
    pub fn spread(&self, uniq: &Bits, tail: &Bits) -> Bits {
        if self.base() == 0 {
            return tail.clone();
        }
        let mut out = Bits::new(self.len());
        // Up to so many names, one thread is done before all of them have looked every entry up (measured).
        if uniq.count() <= 1 << 16 {
            self.mark_each(uniq, &mut out);
        } else {
            self.mark_all(uniq, &mut out);
        }
        tail.iter().for_each(|i| out.set(self.base() + i));
        out
    }

    /// Marks the entries of each marked name.
    fn mark_each(&self, uniq: &Bits, out: &mut Bits) {
        let mut mark = |run: Range<usize>| {
            if !run.is_empty() {
                self.by_name.each(self.first[run.start] as usize..self.first[run.end] as usize, |e| out.set(e as usize));
            }
        };
        // Names next to each other have their entries next to each other.
        let mut run = 0..0;
        for k in uniq.iter() {
            if k != run.end {
                mark(run);
                run = k..k;
            }
            run.end = k + 1;
        }
        mark(run);
    }

    /// The same by looking up whether each entry's name is marked, in parallel.
    fn mark_all(&self, uniq: &Bits, out: &mut Bits) {
        const PART: usize = 1 << 15;
        let words = self.base().div_ceil(64);
        out.words_mut()[..words].par_chunks_mut(PART / 64).enumerate().for_each(|(part, words)| {
            for (i, word) in words.iter_mut().enumerate() {
                let (from, mut bit) = (part * PART + i * 64, 0);
                self.of.each(from..(from + 64).min(self.base()), |k| {
                    *word |= (uniq.get(k as usize) as u64) << bit;
                    bit += 1;
                });
            }
        });
    }
}

/// The names in `parts` ranges with about as many of the `n` entries each.
fn shares(first: &[u32], n: usize, parts: usize) -> Vec<Range<usize>> {
    let last = first.len().saturating_sub(1);
    let at = |p: usize| if p == parts { last } else { first.partition_point(|&f| (f as usize) < n * p / parts).min(last) };
    (0..parts).map(|p| at(p)..at(p + 1)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::cmp_name;

    #[test]
    fn each_name_once() {
        // 300 entries with 90 different names, in some order, plus a few after them.
        let name = |e: u32| format!("n{:02}.txt", (e * 7) % 90).into_bytes();
        let all: Vec<Vec<u8>> = (0..300).map(name).collect();
        let mut order: Vec<(u32, u32)> = (0..300).map(|e| (e, e)).collect();
        order.sort_by(|a, b| cmp_name(&all[a.0 as usize], &all[b.0 as usize]));
        let mut names = Names::laid_out(&mut order, |e| &all[e as usize]);
        names.push(b"n05.txt");
        names.push("\u{e9}.txt".as_bytes());
        assert_eq!((names.base(), names.len(), names.uniq.len()), (300, 302, 90));
        assert!((0..300).all(|e| names.get(e) == all[e]) && names.get(300) == b"n05.txt");
        assert_eq!(names.place(301).0.plain.ids(), [1]);
        // From what the index file keeps, the same again.
        let list = |l: &List| {
            let mut out = List::default();
            (0..l.len()).for_each(|i| out.push(l.get(i)));
            out
        };
        let back = Names::loaded(list(&names.uniq), names.of().clone(), list(&names.tail)).unwrap();
        assert_eq!((&back.by_name, &back.first), (&names.by_name, &names.first));
        assert!(Names::loaded(List::default(), names.of().clone(), List::default()).is_none(), "names that aren't there");
        // Marked names to the entries that have them, both ways.
        for few in [vec![3usize, 4, 5, 89], (0..90).step_by(2).collect(), Vec::new(), (0..90).collect()] {
            let (mut marks, mut tail) = (Bits::new(90), Bits::new(2));
            few.iter().for_each(|&k| marks.set(k));
            tail.set(1);
            let got = names.spread(&marks, &tail);
            let want: Vec<usize> = (0..300).filter(|&e| marks.get(names.of().get(e) as usize)).chain([301]).collect();
            assert_eq!(got.iter().collect::<Vec<_>>(), want);
            let mut all = Bits::new(302);
            names.mark_all(&marks, &mut all);
            all.set(301);
            assert_eq!(all, got);
        }
    }
}
