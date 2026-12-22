//! A plain bit set over entry ids: query results, the live set, stale marks.

use std::ops::Range;

use rayon::prelude::*;

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct Bits {
    words: Vec<u64>,
    len: usize,
}

impl Bits {
    pub fn new(len: usize) -> Bits {
        Bits { words: vec![0; len.div_ceil(64)], len }
    }

    pub fn ones(len: usize) -> Bits {
        let mut b = Bits { words: vec![u64::MAX; len.div_ceil(64)], len };
        b.trim();
        b
    }

    /// A bit per value of a column: does it pass `f`? In parallel, and 64 at a time without a branch, which the
    /// compiler makes SIMD of for a simple `f`.
    pub fn of<T: Copy + Sync>(column: &[T], f: impl Fn(T) -> bool + Sync) -> Bits {
        const PART: usize = 1 << 15;
        let mut bits = Bits::new(column.len());
        bits.words.par_chunks_mut(PART / 64).zip(column.par_chunks(PART)).for_each(|(words, column)| {
            for (word, values) in words.iter_mut().zip(column.chunks(64)) {
                let mut pass = [0u8; 64];
                pass.iter_mut().zip(values).for_each(|(p, &v)| *p = f(v) as u8);
                // The multiplication gathers the low bits of eight bytes in the highest one.
                let eight = |p: &[u8]| u64::from_le_bytes(p.try_into().unwrap()).wrapping_mul(0x0102_0408_1020_4080) >> 56;
                *word = pass.chunks_exact(8).rev().fold(0, |w, p| w << 8 | eight(p));
            }
        });
        bits
    }

    fn trim(&mut self) {
        let extra = self.words.len() * 64 - self.len;
        if extra > 0 {
            if let Some(last) = self.words.last_mut() {
                *last &= u64::MAX >> extra;
            }
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Grows (new bits clear) or shrinks to `len`.
    pub fn resize(&mut self, len: usize) {
        self.words.resize(len.div_ceil(64), 0);
        self.len = len;
        self.trim();
    }

    #[inline]
    pub fn get(&self, i: usize) -> bool {
        i < self.len && self.words[i / 64] >> (i % 64) & 1 != 0
    }

    #[inline]
    pub fn set(&mut self, i: usize) {
        self.words[i / 64] |= 1 << (i % 64);
    }

    #[inline]
    pub fn clear(&mut self, i: usize) {
        self.words[i / 64] &= !(1 << (i % 64));
    }

    pub fn put(&mut self, i: usize, on: bool) {
        if on { self.set(i) } else { self.clear(i) }
    }

    pub fn words(&self) -> &[u64] {
        &self.words
    }

    pub fn words_mut(&mut self) -> &mut [u64] {
        &mut self.words
    }

    pub fn count(&self) -> usize {
        self.words.iter().map(|w| w.count_ones() as usize).sum()
    }

    pub fn any(&self) -> bool {
        self.words.iter().any(|&w| w != 0)
    }

    pub fn and(&mut self, other: &Bits) {
        for (a, b) in self.words.iter_mut().zip(&other.words) {
            *a &= b;
        }
    }

    pub fn or(&mut self, other: &Bits) {
        for (a, b) in self.words.iter_mut().zip(&other.words) {
            *a |= b;
        }
    }

    pub fn and_not(&mut self, other: &Bits) {
        for (a, b) in self.words.iter_mut().zip(&other.words) {
            *a &= !b;
        }
    }

    pub fn not(&mut self) {
        for w in &mut self.words {
            *w = !*w;
        }
        self.trim();
    }

    /// The set bits, in increasing order.
    pub fn iter(&self) -> Ones<'_> {
        self.iter_in(0..self.len)
    }

    /// The set bits in `range`, in increasing order.
    pub fn iter_in(&self, range: Range<usize>) -> Ones<'_> {
        let words = &self.words[..range.end.div_ceil(64).min(self.words.len())];
        let at = range.start / 64;
        let word = words.get(at).map_or(0, |w| w & u64::MAX << (range.start % 64));
        Ones { words, at, word, end: range.end }
    }

    /// Sets the bits `from..to`.
    pub fn set_range(&mut self, from: usize, to: usize) {
        if from >= to {
            return;
        }
        let (a, b) = (from / 64, (to - 1) / 64);
        let (head, tail) = (u64::MAX << (from % 64), u64::MAX >> (63 - (to - 1) % 64));
        if a == b {
            self.words[a] |= head & tail;
            return;
        }
        self.words[a] |= head;
        self.words[a + 1..b].fill(u64::MAX);
        self.words[b] |= tail;
    }
}

/// See [`Bits::iter`].
pub struct Ones<'a> {
    words: &'a [u64],
    /// Which word `word` is what is left of.
    at: usize,
    word: u64,
    end: usize,
}

impl Iterator for Ones<'_> {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<usize> {
        while self.word == 0 {
            self.word = *self.words.get(self.at + 1)?;
            self.at += 1;
        }
        let i = self.at * 64 + self.word.trailing_zeros() as usize;
        if i >= self.end {
            return None;
        }
        self.word &= self.word - 1;
        Some(i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basics() {
        let mut b = Bits::new(130);
        b.set(0);
        b.set(64);
        b.set(129);
        assert_eq!(b.count(), 3);
        assert_eq!(b.iter().collect::<Vec<_>>(), vec![0, 64, 129]);
        b.not();
        assert_eq!(b.count(), 127);
        assert!(!b.get(129) && b.get(128));
        let ones = Bits::ones(130);
        assert_eq!(ones.count(), 130);
        b.resize(200);
        assert!(!b.get(150));
        assert_eq!(b.count(), 127);
        for n in [0, 1, 63, 64, 65, 200, 100_000] {
            let column: Vec<u32> = (0..n).map(|i: u32| i.wrapping_mul(0x9E37_79B9) >> 7).collect();
            let want: Vec<usize> = (0..n as usize).filter(|&i| column[i].is_multiple_of(3)).collect();
            assert_eq!(Bits::of(&column, |v| v.is_multiple_of(3)).iter().collect::<Vec<_>>(), want);
        }
        for (from, to) in [(0, 0), (0, 200), (5, 6), (3, 70), (64, 128), (63, 65), (130, 199), (199, 200), (70, 70)] {
            let mut r = Bits::new(200);
            r.set_range(from, to);
            assert_eq!(r.iter().collect::<Vec<_>>(), (from..to).collect::<Vec<_>>());
            assert_eq!(Bits::ones(200).iter_in(from..to).collect::<Vec<_>>(), (from..to).collect::<Vec<_>>(), "{from}..{to}");
        }
    }
}
