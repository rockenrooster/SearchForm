//! The hot loop: find a needle in the names buffer, ASCII case-insensitively, 32 bytes per step (AVX2, checked at
//! run time; SSE2 otherwise).
//!
//! Generic SIMD substring search (W. Muła): compare two of the needle's bytes, chosen to be rare in file names,
//! against every position at once, and check the whole needle only where both match. Case folding is an OR with
//! 0x20 on bytes that are letters in the needle: `h | 0x20 == b'a'` holds exactly for `a` and `A`.

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

pub struct Needle {
    /// The needle, lowercase where it folds.
    bytes: Vec<u8>,
    /// Per byte: 0x20 when that byte is an ASCII letter compared without case, else 0.
    masks: Vec<u8>,
    /// The two probe positions (rarest bytes first and second).
    p1: usize,
    p2: usize,
    /// A match must not go on from a letter or digit before it / into one after it.
    words: (bool, bool),
}

/// Does `hay` hold a letter or digit that ends just before `at`?
fn letter_before(hay: &[u8], at: usize) -> bool {
    let start = (at.saturating_sub(4)..at).rev().find(|&i| hay[i] & 0xC0 != 0x80);
    start.is_some_and(|i| is_letter(&hay[i..at]))
}

/// Does `hay` (not empty) start with a letter or digit?
fn is_letter(hay: &[u8]) -> bool {
    char::from_u32(crate::index::decode(hay).0).is_some_and(char::is_alphanumeric)
}

/// Rough frequency of each byte in file names: lower means rarer. Letters count without case.
fn commonness(b: u8) -> u8 {
    match b.to_ascii_lowercase() {
        b'e' | b'a' | b'i' | b'o' | b's' | b't' | b'n' | b'r' => 9,
        b'l' | b'c' | b'd' | b'm' | b'p' | b'u' | b'.' | b'0'..=b'9' => 8,
        b'g' | b'h' | b'b' | b'f' | b'_' | b'-' | b'y' | b'w' => 6,
        b'k' | b'v' | b' ' => 5,
        b'x' | b'j' | b'q' | b'z' => 3,
        b'\n' => 4,
        _ => 2,
    }
}

impl Needle {
    pub fn new(text: &[u8], case_sensitive: bool) -> Needle {
        assert!(!text.is_empty());
        let fold = |b: u8| !case_sensitive && b.is_ascii_alphabetic();
        let bytes: Vec<u8> = text.iter().map(|&b| if fold(b) { b.to_ascii_lowercase() } else { b }).collect();
        let masks: Vec<u8> = text.iter().map(|&b| if fold(b) { 0x20 } else { 0 }).collect();
        // The rarest byte, then the rarest at another position (ties: keep them far apart).
        let rank = |i: usize| commonness(bytes[i]);
        let p1 = (0..bytes.len()).min_by_key(|&i| (rank(i), i)).unwrap();
        let p2 = (0..bytes.len())
            .filter(|&i| i != p1)
            .min_by_key(|&i| (rank(i), usize::MAX - i.abs_diff(p1)))
            .unwrap_or(p1);
        let (p1, p2) = (p1.min(p2), p1.max(p2));
        Needle { bytes, masks, p1, p2, words: (false, false) }
    }

    /// The same, matching only where a word starts and / or ends.
    pub fn at_words(self, start: bool, end: bool) -> Needle {
        Needle { words: (start, end), ..self }
    }

    #[inline]
    fn verify(&self, hay: &[u8], at: usize) -> bool {
        let h = &hay[at..at + self.bytes.len()];
        h.iter().zip(&self.bytes).zip(&self.masks).all(|((&h, &b), &m)| h | m == b)
    }

    /// Position of the first match at or after `from`.
    pub fn find(&self, hay: &[u8], mut from: usize) -> Option<usize> {
        loop {
            let at = self.find_bytes(hay, from)?;
            let end = at + self.bytes.len();
            let inside_word = (self.words.0 && letter_before(hay, at)) || (self.words.1 && end < hay.len() && is_letter(&hay[end..]));
            if !inside_word {
                return Some(at);
            }
            from = at + 1;
        }
    }

    #[inline]
    fn find_bytes(&self, hay: &[u8], from: usize) -> Option<usize> {
        if hay.len() < self.bytes.len() || from > hay.len() - self.bytes.len() {
            return None;
        }
        #[cfg(target_arch = "x86_64")]
        {
            if is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 is present (checked just above).
                return unsafe { self.find_avx2(hay, from) };
            }
            // SAFETY: SSE2 is part of x86_64.
            unsafe { self.find_sse2(hay, from) }
        }
        #[cfg(not(target_arch = "x86_64"))]
        self.find_scalar(hay, from)
    }

    #[allow(dead_code)]
    fn find_scalar(&self, hay: &[u8], from: usize) -> Option<usize> {
        (from..=hay.len() - self.bytes.len()).find(|&i| self.verify(hay, i))
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn find_avx2(&self, hay: &[u8], from: usize) -> Option<usize> {
        let last = hay.len() - self.bytes.len(); // last position a match can start at
        let mut i = from;
        unsafe {
            let b1 = _mm256_set1_epi8(self.bytes[self.p1] as i8);
            let b2 = _mm256_set1_epi8(self.bytes[self.p2] as i8);
            let m1 = _mm256_set1_epi8(self.masks[self.p1] as i8);
            let m2 = _mm256_set1_epi8(self.masks[self.p2] as i8);
            let base = hay.as_ptr();
            while i + 32 <= last + 1 {
                let a = _mm256_loadu_si256(base.add(i + self.p1) as *const __m256i);
                let b = _mm256_loadu_si256(base.add(i + self.p2) as *const __m256i);
                let ea = _mm256_cmpeq_epi8(_mm256_or_si256(a, m1), b1);
                let eb = _mm256_cmpeq_epi8(_mm256_or_si256(b, m2), b2);
                let mut bits = _mm256_movemask_epi8(_mm256_and_si256(ea, eb)) as u32;
                while bits != 0 {
                    let j = i + bits.trailing_zeros() as usize;
                    if self.verify(hay, j) {
                        return Some(j);
                    }
                    bits &= bits - 1;
                }
                i += 32;
            }
        }
        (i..=last).find(|&j| self.verify(hay, j))
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "sse2")]
    unsafe fn find_sse2(&self, hay: &[u8], from: usize) -> Option<usize> {
        let last = hay.len() - self.bytes.len();
        let mut i = from;
        unsafe {
            let b1 = _mm_set1_epi8(self.bytes[self.p1] as i8);
            let b2 = _mm_set1_epi8(self.bytes[self.p2] as i8);
            let m1 = _mm_set1_epi8(self.masks[self.p1] as i8);
            let m2 = _mm_set1_epi8(self.masks[self.p2] as i8);
            let base = hay.as_ptr();
            while i + 16 <= last + 1 {
                let a = _mm_loadu_si128(base.add(i + self.p1) as *const __m128i);
                let b = _mm_loadu_si128(base.add(i + self.p2) as *const __m128i);
                let ea = _mm_cmpeq_epi8(_mm_or_si128(a, m1), b1);
                let eb = _mm_cmpeq_epi8(_mm_or_si128(b, m2), b2);
                let mut bits = _mm_movemask_epi8(_mm_and_si128(ea, eb)) as u32;
                while bits != 0 {
                    let j = i + bits.trailing_zeros() as usize;
                    if self.verify(hay, j) {
                        return Some(j);
                    }
                    bits &= bits - 1;
                }
                i += 16;
            }
        }
        (i..=last).find(|&j| self.verify(hay, j))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(n: &Needle, hay: &[u8]) -> Vec<usize> {
        let mut out = Vec::new();
        let mut from = 0;
        while let Some(p) = n.find(hay, from) {
            out.push(p);
            from = p + 1;
        }
        out
    }

    #[test]
    fn finds_like_naive_search() {
        let mut hay = Vec::new();
        for i in 0..2000 {
            hay.extend_from_slice(format!("\nFile_{i}.TXT\nreadme{}.md\nPhoto IMG_{i:04}.jpg", i % 7).as_bytes());
        }
        hay.push(b'\n');
        for (needle, cs) in [
            (&b"img_0"[..], false),
            (b"IMG_0", true),
            (b"img_0", true),
            (b".txt\n", false),
            (b"\nreadme3", false),
            (b"e", false),
            (b"_19", false),
            (b"\nphoto img_1999.jpg\n", false),
        ] {
            let n = Needle::new(needle, cs);
            let naive: Vec<usize> = (0..=hay.len() - needle.len())
                .filter(|&i| {
                    hay[i..i + needle.len()]
                        .iter()
                        .zip(needle)
                        .all(|(&h, &b)| if cs { h == b } else { h.eq_ignore_ascii_case(&b) })
                })
                .collect();
            assert_eq!(all(&n, &hay), naive, "{}", String::from_utf8_lossy(needle));
            assert_eq!(n.find_scalar(&hay, 0), naive.first().copied());
            // SAFETY: SSE2 is part of x86_64.
            assert_eq!(unsafe { n.find_sse2(&hay, 5) }, naive.iter().copied().find(|&p| p >= 5));
        }
        // Whole words: `_` is no letter, others than ASCII ones are.
        let hay = "\ncat_1\ncats\nthe cat\n\u{e9}cat\ncat\u{e9}\nCat".as_bytes();
        let n = Needle::new(b"cat", false).at_words(true, true);
        assert_eq!(all(&n, hay), [1, 16, 32]);
        // Letters fold; punctuation that differs only in bit 0x20 does not.
        let n = Needle::new(b"a@", false);
        assert_eq!(n.find(b"xxA@", 0), Some(2));
        assert_eq!(n.find(b"xxa`", 0), None);
    }
}
