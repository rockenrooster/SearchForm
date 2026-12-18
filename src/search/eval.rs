//! Runs a parsed search over the index and returns the matching entries as a bit set.
//!
//! A search is first compiled (needles, regexes), then evaluated:
//! - Over all entries at once, in parallel chunks of 64-aligned entries (no two threads share a result word):
//!   - names: one SIMD scan of the names buffer per needle ([`Needle`]); a match is mapped to its entry and the
//!     scan jumps to the next name. Regexes use the regex crate over the same buffer.
//!   - paths: a literal `a\b\c` is "a component ending in a, then b, then one starting with c": per-component
//!     buffer scans joined through parent links, then everything below a hit is marked. No paths are built.
//!   - sizes, dates, attributes: straight column scans.
//! - Entry by entry, for the later terms of an AND once the first (cheapest) term has left few candidates:
//!   `C:\Users\ *.lnk` scans names once for `.lnk` and checks the path of those few hundred hits only.

use rayon::prelude::*;
use regex::bytes::{Regex, RegexBuilder};

use super::simd::Needle;
use super::{DateField, Dupe, Leaf, Node, Text, TextKind};
use crate::index::sort::{self, SortKey};
use crate::index::{Bits, Index, NONE, filetime};

/// Entries per parallel chunk (a multiple of 64).
const CHUNK: usize = 1 << 15;

pub fn run(idx: &Index, node: &Node) -> Result<Bits, String> {
    let c = compile(idx, node)?;
    let mut b = bulk(idx, &c);
    b.and(&idx.alive);
    Ok(b)
}

/// How a name is searched for.
enum NameMatch {
    /// SIMD scan for these bytes; `lead` = leading `\n`s (the match's entry starts that far in).
    Needle(Needle, usize),
    /// A regex; true: only right against one name at a time (`\A` and `\z`, or multi-line mode switched off).
    Regex(Regex, bool),
}

enum Test {
    Name(NameMatch),
    /// A literal in the full path (folded to lowercase unless `case`).
    PathLiteral { text: String, needle: Needle, case: bool, whole: bool, starts: bool, ends: bool },
    PathRegex(Regex),
    Ext(Vec<Vec<u8>>),
    Size(u64, u64),
    Date(DateField, u64, u64),
    Attr(u32, u32),
    Folder,
    File,
    /// Children of this entry (None: the folder isn't indexed).
    Parent(Option<u32>),
    Len(u64, u64),
    Depth(u64, u64),
    Empty,
    Root,
    /// Duplicates: found over a whole result set at once (the AND they are in, else everything), never per entry;
    /// inside OR or NOT they are the duplicates among all entries, worked out once.
    Dupe(Dupe, std::sync::OnceLock<Bits>),
}

enum Compiled {
    All,
    Leaf(Test, u32),
    Not(Box<Compiled>),
    And(Vec<Compiled>),
    Or(Vec<Compiled>),
}

fn cost(c: &Compiled) -> u32 {
    match c {
        Compiled::All => 0,
        Compiled::Leaf(_, cost) => *cost,
        Compiled::Not(x) => cost(x),
        Compiled::And(v) | Compiled::Or(v) => v.iter().map(cost).sum::<u32>().max(6),
    }
}

fn compile(idx: &Index, node: &Node) -> Result<Compiled, String> {
    Ok(match node {
        Node::All => Compiled::All,
        Node::Not(x) => Compiled::Not(Box::new(compile(idx, x)?)),
        Node::And(v) => Compiled::And(v.iter().map(|x| compile(idx, x)).collect::<Result<_, _>>()?),
        Node::Or(v) => Compiled::Or(v.iter().map(|x| compile(idx, x)).collect::<Result<_, _>>()?),
        Node::Leaf(l) => {
            let (test, cost) = match l {
                Leaf::Text(t) => compile_text(t)?,
                Leaf::Ext(exts) => (Test::Ext(exts.iter().map(|e| e.as_bytes().to_vec()).collect()), 1),
                &Leaf::Size(lo, hi) => (Test::Size(lo, hi), 1),
                &Leaf::Date(f, lo, hi) => (Test::Date(f, lo, hi), 1),
                &Leaf::Attr(m, n) => (Test::Attr(m, n), 1),
                Leaf::Folder => (Test::Folder, 1),
                Leaf::File => (Test::File, 1),
                Leaf::Parent(p) => (Test::Parent(idx.lookup(p)), 0),
                &Leaf::Len(lo, hi) => (Test::Len(lo, hi), 1),
                &Leaf::Depth(lo, hi) => (Test::Depth(lo, hi), 3),
                Leaf::Empty => (Test::Empty, 1),
                Leaf::Root => (Test::Root, 0),
                &Leaf::Dupe(d) => (Test::Dupe(d, std::sync::OnceLock::new()), 50),
            };
            Compiled::Leaf(test, cost)
        }
    })
}

fn regex(pattern: &str, case: bool, multi_line: bool) -> Result<Regex, String> {
    RegexBuilder::new(pattern)
        .case_insensitive(!case)
        .multi_line(multi_line)
        .unicode(true)
        .size_limit(64 << 20)
        .build()
        .map_err(|e| format!("Invalid regular expression: {}", e.to_string().lines().last().unwrap_or("")))
}

/// Folds differently than ASCII-only folding would (non-ASCII letters).
fn needs_unicode_fold(s: &str) -> bool {
    s.chars().any(|c| !c.is_ascii() && (c.to_lowercase().ne(std::iter::once(c)) || c.to_uppercase().ne(std::iter::once(c))))
}

/// Wildcards to a regex body: `*` any run, `?` one character (never a `\n`, so never crossing names). In bytes, so
/// that a name with an unpaired surrogate (valid on NTFS, not UTF-8) matches too.
fn wildcard_body(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '*' => out.push_str(r"(?-u:[^\n])*"),
            '?' => out.push_str(r"(?-u:[\x00-\x09\x0B-\x7F]|[\xC2-\xF4][\x80-\xBF]{1,3})"),
            c => out.push_str(&regex::escape(c.encode_utf8(&mut [0; 4]))),
        }
    }
    out
}

/// What a regex for a literal text needs around it: the anchors of `wfn:`, `startwith:` and `endwith:`, and with
/// whole words a boundary wherever the text itself begins or ends in a word ("(2019)" is a word of its own).
fn edges(t: &Text) -> (&'static str, &'static str) {
    let word = |c: Option<char>| t.mods.whole_word && c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let start = if t.mods.whole_name || t.kind == TextKind::StartsWith { "^" } else if word(t.text.chars().next()) { r"\b" } else { "" };
    let end = if t.mods.whole_name || t.kind == TextKind::EndsWith { "$" } else if word(t.text.chars().last()) { r"\b" } else { "" };
    (start, end)
}

/// A name needle with `\n` anchors: (bytes, leading anchors).
fn anchored(text: &str, start: bool, end: bool, case: bool) -> NameMatch {
    let bytes = format!("{}{text}{}", if start { "\n" } else { "" }, if end { "\n" } else { "" }).into_bytes();
    NameMatch::Needle(Needle::new(&bytes, case), start as usize)
}

fn name_matcher(t: &Text) -> Result<(NameMatch, u32), String> {
    let m = t.mods;
    if m.regex {
        let single = ["\\A", "\\z", "(?-m"].iter().any(|x| t.text.contains(x));
        return Ok((NameMatch::Regex(regex(&t.text, m.case, true)?, single), 5));
    }
    let unicode = !m.case && needs_unicode_fold(&t.text);
    if t.has_wildcards() {
        // `*.mp3`, `abc*`, `*abc*`: really "ends with", "starts with", "contains": a needle, not a regex.
        let core = t.text.trim_matches('*');
        let lead = t.text.starts_with('*');
        let trail = t.text.ends_with('*');
        if t.kind == TextKind::Contains && !core.is_empty() && !core.contains(['*', '?']) && !unicode {
            return Ok((anchored(core, !lead, !trail, m.case), 2));
        }
        let body = wildcard_body(&t.text);
        let pat = match t.kind {
            TextKind::StartsWith => format!("^{body}"),
            TextKind::EndsWith => format!("{body}$"),
            TextKind::Contains => format!("^{body}$"), // wildcards match the whole name
        };
        return Ok((NameMatch::Regex(regex(&pat, m.case, true)?, false), 5));
    }
    if m.whole_word || unicode {
        let (start, end) = edges(t);
        let pat = format!("{start}{}{end}", regex::escape(&t.text));
        return Ok((NameMatch::Regex(regex(&pat, m.case, true)?, false), 5));
    }
    let (start, end) = (m.whole_name || t.kind == TextKind::StartsWith, m.whole_name || t.kind == TextKind::EndsWith);
    Ok((anchored(&t.text, start, end, m.case), 2))
}

fn compile_text(t: &Text) -> Result<(Test, u32), String> {
    if !t.on_path() {
        let (m, cost) = name_matcher(t)?;
        return Ok((Test::Name(m), cost));
    }
    let m = t.mods;
    let text = if m.regex { t.text.clone() } else { t.text.replace('/', "\\") };
    if m.regex || t.has_wildcards() || m.whole_word || (!m.case && needs_unicode_fold(&text)) {
        let pat = if m.regex {
            text.clone()
        } else if t.has_wildcards() {
            let body = wildcard_body(&text);
            match t.kind {
                TextKind::StartsWith => format!("^{body}"),
                TextKind::EndsWith => format!("{body}$"),
                TextKind::Contains => format!("^{body}$"),
            }
        } else {
            let (start, end) = edges(&Text { text: text.clone(), ..t.clone() });
            format!("{start}{}{end}", regex::escape(&text))
        };
        return Ok((Test::PathRegex(regex(&pat, m.case, false)?), 7));
    }
    let needle = Needle::new(text.as_bytes(), m.case);
    let (starts, ends) = (m.whole_name || t.kind == TextKind::StartsWith, m.whole_name || t.kind == TextKind::EndsWith);
    Ok((Test::PathLiteral { text, needle, case: m.case, whole: m.whole_name, starts, ends }, 4))
}

/// The entry's name with the `\n` before and after it (what anchored needles expect).
#[inline]
fn name_hay(idx: &Index, e: usize) -> &[u8] {
    &idx.names[idx.off(e) - 1..idx.off(e + 1)]
}

fn ext_matches(exts: &[Vec<u8>], idx: &Index, e: usize) -> bool {
    if idx.is_dir(e as u32) {
        return false;
    }
    let name = idx.name(e as u32);
    match memchr::memrchr(b'.', name) {
        Some(dot) if dot > 0 => {
            let ext = &name[dot + 1..];
            exts.iter().any(|x| x.eq_ignore_ascii_case(ext))
        }
        _ => false,
    }
}

#[inline]
fn date_in(secs: u32, lo: u64, hi: u64) -> bool {
    let t = filetime(secs);
    t >= lo && t < hi
}

#[inline]
fn attr_has(idx: &Index, e: usize, must: u32, not: u32) -> bool {
    let a = idx.attr(e as u32);
    a & must == must && a & not == 0
}

/// One entry against one test.
fn test(idx: &Index, t: &Test, e: usize, buf: &mut Vec<u8>) -> bool {
    match t {
        Test::Name(NameMatch::Needle(n, _)) => n.find(name_hay(idx, e), 0).is_some(),
        Test::Name(NameMatch::Regex(re, _)) => re.is_match(idx.name(e as u32)),
        Test::PathLiteral { text, needle, case, whole, starts, ends } => {
            buf.clear();
            idx.path_into(e as u32, buf);
            let t = text.as_bytes();
            let eq = |a: &[u8]| if *case { a == t } else { a.eq_ignore_ascii_case(t) };
            match (whole, starts, ends) {
                (true, _, _) => eq(buf),
                (false, true, _) => buf.len() >= t.len() && eq(&buf[..t.len()]),
                (false, false, true) => buf.len() >= t.len() && eq(&buf[buf.len() - t.len()..]),
                _ => needle.find(buf, 0).is_some(),
            }
        }
        Test::PathRegex(re) => {
            buf.clear();
            idx.path_into(e as u32, buf);
            re.is_match(buf)
        }
        Test::Ext(exts) => ext_matches(exts, idx, e),
        // Folders by their total size, as Everything does with folder sizes indexed.
        &Test::Size(lo, hi) => (lo..=hi).contains(&idx.size(e as u32)),
        &Test::Date(f, lo, hi) => {
            let t = match f {
                DateField::Modified => idx.mtime[e],
                DateField::Created => idx.ctime[e],
            };
            date_in(t, lo, hi)
        }
        &Test::Attr(must, not) => attr_has(idx, e, must, not),
        Test::Folder => idx.is_dir(e as u32),
        Test::File => !idx.is_dir(e as u32),
        &Test::Parent(p) => p.is_some_and(|p| idx.parent[e] == p),
        &Test::Len(lo, hi) => (lo..=hi).contains(&(idx.name(e as u32).iter().filter(|&&b| b & 0xC0 != 0x80).count() as u64)),
        &Test::Depth(lo, hi) => (lo..=hi).contains(&(idx.depth(e as u32) as u64)),
        Test::Empty => idx.is_dir(e as u32) && idx.first_child[e] == NONE,
        Test::Root => idx.parent[e] == NONE,
        Test::Dupe(d, all) => all.get_or_init(|| dupes_within(idx, &idx.alive, *d)).get(e),
    }
}

/// The entries of `hits` that share their name (or size) with another entry of `hits`: equal keys sit next to
/// each other in the key's order, so one pass over the hits in that order finds them.
pub fn dupes_within(idx: &Index, hits: &Bits, d: Dupe) -> Bits {
    let mut out = Bits::new(idx.len());
    let (key, same): (SortKey, &dyn Fn(u32, u32) -> bool) = match d {
        Dupe::Name => (SortKey::Name, &|a, b| crate::index::eq_fold(idx.name(a), idx.name(b))),
        Dupe::Size => (SortKey::Size, &|a, b| idx.size(a) == idx.size(b)),
    };
    let mut hits = hits.clone();
    hits.and(&idx.alive);
    if d == Dupe::Size {
        // Files only, and not the empty ones (every empty file has the same size).
        for e in hits.iter().collect::<Vec<_>>() {
            if idx.is_dir(e as u32) || idx.size(e as u32) == 0 {
                hits.clear(e);
            }
        }
    }
    let ids = sort::ordered(idx, &hits, key, false);
    let mut i = 0;
    while i < ids.len() {
        let first = ids.get(i).unwrap();
        let mut j = i + 1;
        while j < ids.len() && same(first, ids.get(j).unwrap()) {
            j += 1;
        }
        if j - i > 1 {
            for k in i..j {
                out.set(ids.get(k).unwrap() as usize);
            }
        }
        i = j;
    }
    out
}

fn one(idx: &Index, c: &Compiled, e: usize, buf: &mut Vec<u8>) -> bool {
    match c {
        Compiled::All => true,
        Compiled::Leaf(t, _) => test(idx, t, e, buf),
        Compiled::Not(x) => !one(idx, x, e, buf),
        Compiled::And(v) => v.iter().all(|x| one(idx, x, e, buf)),
        Compiled::Or(v) => v.iter().any(|x| one(idx, x, e, buf)),
    }
}

/// Works out the duplicates a term needs before entries are checked in parallel: worked out within that, the check
/// of one entry could end up waiting for itself (a worker that waits takes up other entries).
fn prepare(idx: &Index, c: &Compiled) {
    match c {
        Compiled::Leaf(Test::Dupe(d, all), _) => {
            all.get_or_init(|| dupes_within(idx, &idx.alive, *d));
        }
        Compiled::Not(x) => prepare(idx, x),
        Compiled::And(v) | Compiled::Or(v) => v.iter().for_each(|x| prepare(idx, x)),
        _ => {}
    }
}

/// Keeps only the candidates in `acc` that pass `c`, testing each one (in parallel).
fn filter(idx: &Index, acc: &mut Bits, c: &Compiled) {
    let n = idx.len();
    acc.words_mut().par_chunks_mut(CHUNK / 64).enumerate().for_each(|(ci, words)| {
        let mut buf = Vec::new();
        for (wi, w) in words.iter_mut().enumerate() {
            let mut bits = *w;
            while bits != 0 {
                let b = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let e = ci * CHUNK + wi * 64 + b;
                if e >= n || !one(idx, c, e, &mut buf) {
                    *w &= !(1u64 << b);
                }
            }
        }
    });
}

fn bulk(idx: &Index, c: &Compiled) -> Bits {
    let n = idx.len();
    match c {
        Compiled::All => Bits::ones(n),
        Compiled::Leaf(t, _) => bulk_test(idx, t),
        Compiled::Not(x) => {
            let mut b = bulk(idx, x);
            b.not();
            b
        }
        Compiled::Or(items) => {
            let mut acc = Bits::new(n);
            for it in items {
                acc.or(&bulk(idx, it));
            }
            acc
        }
        Compiled::And(items) => {
            // The cheapest term over everything; the rest over what is left, entry by entry once that is few.
            let mut order: Vec<&Compiled> = items.iter().collect();
            order.sort_by_key(|c| cost(c));
            // Duplicates are looked for among what the other terms leave.
            let dupes: Vec<Dupe> = order.iter().filter_map(|c| if let Compiled::Leaf(Test::Dupe(d, _), _) = c { Some(*d) } else { None }).collect();
            order.retain(|c| !matches!(c, Compiled::Leaf(Test::Dupe(..), _)));
            let mut acc: Option<Bits> = None;
            for it in order {
                match &mut acc {
                    None => acc = Some(bulk(idx, it)),
                    Some(a) => {
                        let left = a.count();
                        if left == 0 {
                            break;
                        }
                        if left < n / 32 {
                            prepare(idx, it);
                            filter(idx, a, it);
                        } else {
                            a.and(&bulk(idx, it));
                        }
                    }
                }
            }
            let mut acc = acc.unwrap_or_else(|| Bits::ones(n));
            for d in dupes {
                acc = dupes_within(idx, &acc, d);
            }
            acc
        }
    }
}

fn bulk_test(idx: &Index, t: &Test) -> Bits {
    let n = idx.len();
    match t {
        Test::Name(NameMatch::Needle(needle, lead)) => scan_needle(idx, needle, *lead),
        Test::Name(NameMatch::Regex(re, false)) => scan_regex(idx, re),
        Test::Name(NameMatch::Regex(re, true)) => par_bits(n, |e| re.is_match(idx.name(e as u32))),
        Test::PathLiteral { text, case, whole, starts, ends, .. } => path_literal(idx, text, *case, *whole || (*starts && *ends), *starts, *ends),
        Test::Parent(p) => {
            let mut b = Bits::new(n);
            if let Some(p) = p {
                for c in idx.children(*p) {
                    b.set(c as usize);
                }
            }
            b
        }
        Test::Root => {
            let mut b = Bits::new(n);
            for r in &idx.roots {
                b.set(r.entry as usize);
            }
            b
        }
        &Test::Dupe(d, _) => dupes_within(idx, &Bits::ones(n), d),
        // Column scans: the test is picked once, not for each entry.
        &Test::Size(lo, hi) => par_bits(n, |e| (lo..=hi).contains(&idx.size(e as u32))),
        &Test::Date(DateField::Modified, lo, hi) => par_bits(n, |e| date_in(idx.mtime[e], lo, hi)),
        &Test::Date(DateField::Created, lo, hi) => par_bits(n, |e| date_in(idx.ctime[e], lo, hi)),
        &Test::Attr(must, not) => par_bits(n, |e| attr_has(idx, e, must, not)),
        Test::Folder => par_bits(n, |e| idx.is_dir(e as u32)),
        Test::File => par_bits(n, |e| !idx.is_dir(e as u32)),
        Test::Ext(exts) => par_bits(n, |e| ext_matches(exts, idx, e)),
        other => par_bits(n, |e| test(idx, other, e, &mut Vec::new())),
    }
}

/// A bit per entry from a predicate, in parallel.
pub fn par_bits(n: usize, f: impl Fn(usize) -> bool + Sync) -> Bits {
    let mut bits = Bits::new(n);
    bits.words_mut().par_chunks_mut(CHUNK / 64).enumerate().for_each(|(ci, words)| {
        let base = ci * CHUNK;
        for (wi, w) in words.iter_mut().enumerate() {
            let start = base + wi * 64;
            let mut v = 0u64;
            for b in 0..64.min(n.saturating_sub(start)) {
                if f(start + b) {
                    v |= 1 << b;
                }
            }
            *w = v;
        }
    });
    bits
}

/// The bytes of chunk `ci` (entries `e0..e1`): from the `\n` before `e0` through the `\n` after `e1 - 1`.
fn chunk_hay(idx: &Index, e0: usize, e1: usize) -> (usize, &[u8]) {
    let start = idx.off(e0) - 1;
    (start, &idx.names[start..idx.off(e1)])
}

/// The entry in `e..e1` whose name holds byte `q` (galloping from `e`).
#[inline]
fn advance(idx: &Index, mut e: usize, e1: usize, q: usize) -> usize {
    let off = &idx.name_off;
    let mut step = 1;
    while e + step < e1 && off[e + step] as usize <= q {
        e += step;
        step *= 2;
    }
    // Now off[e] <= q, and the answer is below e + step.
    let hi = (e + step).min(e1);
    e + off[e..hi].partition_point(|&o| o as usize <= q) - 1
}

pub fn scan_needle(idx: &Index, needle: &Needle, lead: usize) -> Bits {
    let n = idx.len();
    let mut bits = Bits::new(n);
    bits.words_mut().par_chunks_mut(CHUNK / 64).enumerate().for_each(|(ci, words)| {
        let e0 = ci * CHUNK;
        let e1 = (e0 + CHUNK).min(n);
        let (start, hay) = chunk_hay(idx, e0, e1);
        let mut pos = 0;
        let mut e = e0;
        while let Some(p) = needle.find(hay, pos) {
            e = advance(idx, e, e1, start + p + lead);
            let rel = e - e0;
            words[rel / 64] |= 1 << (rel % 64);
            // On to the next name: its leading '\n' is where a match for it could start.
            pos = idx.off(e + 1) - 1 - start;
        }
    });
    bits
}

pub fn scan_regex(idx: &Index, re: &Regex) -> Bits {
    let n = idx.len();
    let mut bits = Bits::new(n);
    bits.words_mut().par_chunks_mut(CHUNK / 64).enumerate().for_each(|(ci, words)| {
        let e0 = ci * CHUNK;
        let e1 = (e0 + CHUNK).min(n);
        let (start, hay) = chunk_hay(idx, e0, e1);
        let mut set = |e: usize| {
            let rel = e - e0;
            words[rel / 64] |= 1 << (rel % 64);
        };
        let mut pos = 1; // just after the leading '\n'
        let mut e = e0;
        while pos < hay.len() {
            let Some(m) = re.find_at(hay, pos) else { break };
            let (s, end) = (m.start(), m.end());
            if s >= hay.len() {
                break; // an empty match after the last name's '\n' is no name of this chunk
            }
            let first = advance(idx, e, e1, start + s.max(1));
            if hay[s..end].contains(&b'\n') {
                // The match crossed names (a regex with \s, \n...): check each name it spans on its own.
                let last = advance(idx, first, e1, start + end.max(1) - 1);
                for x in first..=last {
                    if re.is_match(idx.name(x as u32)) {
                        set(x);
                    }
                }
                e = last;
            } else {
                set(first);
                e = first;
            }
            pos = idx.off(e + 1) - start; // the start of the next name
        }
    });
    bits
}

/// Entries whose full path contains (or, with `whole`, is; with `starts`/`ends`, starts or ends with) `text`.
pub fn path_literal(idx: &Index, text: &str, case: bool, whole: bool, starts: bool, ends: bool) -> Bits {
    let n = idx.len();
    let starts = starts || whole;
    let ends = ends || whole;
    let mut segs: Vec<&str> = text.split('\\').collect();
    // A trailing `\` means "inside": the hits are the folders, and only what is below them matches.
    let inside = segs.len() > 1 && segs.last() == Some(&"") && !ends;
    if inside {
        segs.pop();
    }
    let k = segs.len() - 1;
    // Roots that are folders (`E:\Photos`, `\\nas\media`) are one entry with several parts of the path in its name,
    // which the text's parts can't match one at a time: they match by path, whole (the text is in it) or at its
    // end (the text goes on in the entries below).
    let fold = |s: &str| if case { s.to_string() } else { s.to_ascii_lowercase() };
    let folders: Vec<(usize, String)> =
        idx.roots.iter().filter(|r| r.path.contains('\\') && idx.is_alive(r.entry)).map(|r| (r.entry as usize, fold(&r.path))).collect();
    let t = fold(text);
    let holds: Vec<usize> = folders
        .iter()
        .filter(|(_, p)| match (starts, ends) {
            (true, true) => *p == t,
            (true, false) => p.starts_with(&t),
            (false, true) => p.ends_with(&t),
            (false, false) => p.contains(&t),
        })
        .map(|(e, _)| *e)
        .collect();
    // (A root whose path ends with the parts up to i, for which the parts after i go on below it.)
    let ends_at = |i: usize, p: &str| {
        let part = fold(&segs[..=i].join("\\"));
        (i < k || inside) && if starts { *p == part } else { p.ends_with(&part) }
    };
    let last_root = (0..=k).rev().find(|&i| folders.iter().any(|(_, p)| ends_at(i, p)));
    // Hits of segment i, each needing segment i-1 on its parent.
    let mut hits = Bits::new(0);
    for (i, seg) in segs.iter().enumerate() {
        let first = i == 0;
        let last = i == k;
        // The first segment ends a component, the last starts one, the middle ones are whole components.
        let pre = !first || starts;
        let post = !last || ends || inside;
        let b = if seg.is_empty() && !(pre && post) {
            Bits::ones(n)
        } else {
            let needle = Needle::new(format!("{}{seg}{}", if pre { "\n" } else { "" }, if post { "\n" } else { "" }).as_bytes(), case);
            scan_needle(idx, &needle, pre as usize)
        };
        hits = if first {
            let mut b = b;
            if starts {
                // The path must start here: only roots.
                for e in b.iter().collect::<Vec<_>>() {
                    if idx.parent[e] != NONE {
                        b.clear(e);
                    }
                }
            }
            b
        } else {
            let mut out = Bits::new(n);
            for e in b.iter() {
                let p = idx.parent[e];
                if p != NONE && hits.get(p as usize) {
                    out.set(e);
                }
            }
            out
        };
        for (e, p) in &folders {
            if ends_at(i, p) {
                hits.set(*e);
            }
        }
        if !hits.any() && last_root.is_none_or(|r| r <= i) {
            break;
        }
    }
    if !inside {
        holds.iter().for_each(|&e| hits.set(e));
    }
    if ends {
        return hits; // the path ends at the hit itself: nothing below it matches
    }
    // Everything below a hit contains it too.
    let mut found = if inside { Bits::new(n) } else { hits.clone() };
    if inside {
        for &e in &holds {
            found.set(e);
            hits.set(e);
        }
    }
    let mut stack = Vec::new();
    for e in hits.iter() {
        stack.push(e as u32);
        while let Some(x) = stack.pop() {
            for c in idx.children(x) {
                if !found.get(c as usize) {
                    found.set(c as usize);
                    stack.push(c);
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::tests::*;
    use crate::search::{Mods, parse};

    fn find(idx: &Index, q: &str) -> Vec<String> {
        let node = parse(q, Mods::default()).unwrap();
        let mut v: Vec<String> = run(idx, &node).unwrap().iter().map(|e| idx.path(e as u32)).collect();
        v.sort();
        v
    }

    #[test]
    fn names() {
        let x = sample();
        assert_eq!(find(&x, "NOTE"), vec![r"C:\Windows\System32\notepad.exe"]);
        assert_eq!(find(&x, "case:NOTE"), Vec::<String>::new());
        assert_eq!(find(&x, "case:note"), vec![r"C:\Windows\System32\notepad.exe"]);
        assert_eq!(find(&x, "*.txt"), vec![r"C:\Users\a.TXT"]);
        assert_eq!(find(&x, "s*"), vec![r"C:\Windows\System32", r"D:\Music\song.mp3"]);
        assert_eq!(find(&x, "*ws*"), vec![r"C:\Windows"]);
        assert_eq!(find(&x, "win*.ini"), vec![r"C:\Windows\win.ini"]);
        assert_eq!(find(&x, "s?ng.*"), vec![r"D:\Music\song.mp3"]);
        assert_eq!(find(&x, "win"), vec![r"C:\Windows", r"C:\Windows\win.ini"]);
        assert_eq!(find(&x, "wfn:win.ini"), vec![r"C:\Windows\win.ini"]);
        assert_eq!(find(&x, "startwith:win"), vec![r"C:\Windows", r"C:\Windows\win.ini"]);
        assert_eq!(find(&x, "endwith:s"), vec![r"C:\Users", r"C:\Windows"]);
        assert_eq!(find(&x, "regex:^[a-c]\\."), vec![r"C:\Users\a.TXT"]);
        assert_eq!(find(&x, "win !ini"), vec![r"C:\Windows"]);
        assert_eq!(find(&x, "mp3|txt"), vec![r"C:\Users\a.TXT", r"D:\Music\song.mp3"]);
        assert_eq!(find(&x, "ww:win"), vec![r"C:\Windows\win.ini"]);
        assert_eq!(find(&x, "ext:mp3;exe").len(), 2);
        assert_eq!(find(&x, "audio:"), vec![r"D:\Music\song.mp3"]);
        // Folders by their total size, as in Everything.
        assert_eq!(find(&x, "size:>1mb"), vec!["D:", r"D:\Music", r"D:\Music\song.mp3"]);
        assert_eq!(find(&x, "size:>1mb file:"), vec![r"D:\Music\song.mp3"]);
        assert_eq!(find(&x, "folder: s"), vec![r"C:\Users", r"C:\Windows", r"C:\Windows\System32", r"D:\Music"]);
        assert_eq!(find(&x, "parent:c:\\windows"), vec![r"C:\Windows\System32", r"C:\Windows\win.ini"]);
        assert_eq!(find(&x, "root:"), vec!["C:", "D:"]);
        assert_eq!(find(&x, "depth:3"), vec![r"C:\Windows\System32\notepad.exe"]);
        assert_eq!(find(&x, "len:<=5"), vec!["C:", r"C:\Users", r"C:\Users\a.TXT", "D:", r"D:\Music"]);
        assert_eq!(find(&x, "").len(), 10);
    }

    #[test]
    fn dates() {
        let (lo, hi) = crate::search::values::parse_date_range("2026-05-01").unwrap();
        let mut x = crate::index::Index::new();
        let r = x.add_root("C:", meta_dir());
        for (name, t) in [("before", lo - 1), ("first", lo), ("last", hi - 1), ("after", hi), ("none", 0)] {
            x.push(r, name.as_bytes(), crate::index::Meta { mtime: t, ctime: t, ..meta_file(1, 0) });
        }
        for q in ["dm:2026-05-01", "dc:2026-05-01"] {
            assert_eq!(find(&x, &format!("{q} file:")), vec![r"C:\first", r"C:\last"], "{q}");
        }
        assert_eq!(find(&x, "dm:<2026-05-01 file:"), vec![r"C:\before", r"C:\none"]);
    }

    #[test]
    fn duplicates() {
        let mut x = sample();
        let users = x.lookup(r"C:\Users").unwrap();
        x.push(users, b"WIN.INI", meta_file(10, 4));
        x.push(users, b"other.bin", meta_file(1000, 4));
        assert_eq!(find(&x, "dupe:"), vec![r"C:\Users\WIN.INI", r"C:\Windows\win.ini"]);
        assert_eq!(find(&x, "dupe: users"), Vec::<String>::new(), "a duplicate needs a twin among the results");
        assert_eq!(find(&x, "sizedupe:"), vec![r"C:\Users\WIN.INI", r"C:\Users\a.TXT", r"C:\Users\other.bin", r"C:\Windows\win.ini"]);
        assert_eq!(find(&x, "sizedupe: ext:ini"), vec![r"C:\Users\WIN.INI", r"C:\Windows\win.ini"]);
        assert_eq!(find(&x, "dupe:|song"), vec![r"C:\Users\WIN.INI", r"C:\Windows\win.ini", r"D:\Music\song.mp3"]);
    }

    #[test]
    fn paths() {
        let x = sample();
        assert_eq!(find(&x, r"windows\sys"), vec![r"C:\Windows\System32", r"C:\Windows\System32\notepad.exe"]);
        assert_eq!(find(&x, r"dows\system32\note"), vec![r"C:\Windows\System32\notepad.exe"]);
        assert_eq!(find(&x, r"c:\windows\"), vec![r"C:\Windows\System32", r"C:\Windows\System32\notepad.exe", r"C:\Windows\win.ini"]);
        assert_eq!(find(&x, r"\music"), vec![r"D:\Music", r"D:\Music\song.mp3"]);
        assert_eq!(find(&x, r"s\a"), vec![r"C:\Users\a.TXT"]);
        assert_eq!(find(&x, r"ws\s"), vec![r"C:\Windows\System32", r"C:\Windows\System32\notepad.exe"]);
        assert_eq!(find(&x, "path:music"), vec![r"D:\Music", r"D:\Music\song.mp3"]);
        assert_eq!(find(&x, r"c:\*.exe"), vec![r"C:\Windows\System32\notepad.exe"]);
        assert_eq!(find(&x, r"wfn:c:\users\a.txt"), vec![r"C:\Users\a.TXT"]);
        assert_eq!(find(&x, r"wfn:users\a.txt"), Vec::<String>::new());
        assert_eq!(find(&x, r"c:\users b"), Vec::<String>::new());
        assert_eq!(find(&x, r"c:\users a"), vec![r"C:\Users\a.TXT"]);
        assert_eq!(find(&x, r"c:\windows\ *.ini"), vec![r"C:\Windows\win.ini"]);
        assert_eq!(find(&x, r"startwith:c:\win"), vec![r"C:\Windows", r"C:\Windows\System32", r"C:\Windows\System32\notepad.exe", r"C:\Windows\win.ini"]);
    }

    #[test]
    fn whole_words_and_anchors() {
        let mut x = crate::index::Index::new();
        let r = x.add_root("C:", meta_dir());
        for n in ["desktop.ini", "old desktop.ini.txt", "Film (2019).mkv", "x(2019)y.mkv", "catalog.txt", "cat.txt", "J\u{fc}rgen"] {
            x.push(r, n.as_bytes(), meta_file(1, 1));
        }
        assert_eq!(find(&x, "ww:wfn:desktop.ini"), vec![r"C:\desktop.ini"]);
        assert_eq!(find(&x, "ww:cat"), vec![r"C:\cat.txt"]);
        assert_eq!(find(&x, "ww:(2019)"), vec![r"C:\Film (2019).mkv", r"C:\x(2019)y.mkv"], "a word's edge only where the text has one");
        assert_eq!(find(&x, "ww:startwith:cat"), vec![r"C:\cat.txt"]);
        assert_eq!(find(&x, "wfn:c:\\J\u{dc}RGEN"), vec!["C:\\J\u{fc}rgen"], "the whole path, in any script");
        assert_eq!(find(&x, r"path:regex:[\\/]desktop[.]ini$"), vec![r"C:\desktop.ini"]);
    }

    #[test]
    fn regexes_by_name_across_chunks() {
        let mut x = crate::index::Index::new();
        let r = x.add_root("C:", meta_dir());
        for i in 0..70_000u32 {
            let dot = if i % 1000 == 0 { "" } else { ".bak" };
            x.push(r, format!("file{i}{dot}").as_bytes(), meta_file(1, 1));
        }
        // Each chunk of entries ends with the '\n' of its last name: nothing after it is a name.
        assert_eq!(find(&x, "regex:^[^.]*$ file:").len(), 70);
        assert_eq!(find(&x, r"regex:\.bak\z").len(), 70_000 - 70);
        assert_eq!(find(&x, r"regex:\Afile7\.bak\z"), vec![r"C:\file7.bak"]);
        // An unpaired surrogate (a name cut in an emoji) is one character of a name like any other.
        let mut odd = Vec::new();
        crate::index::push_wtf8(&mut odd, &[0x61, 0xD83D, 0x62]);
        x.push(r, &odd, meta_file(1, 1));
        assert_eq!(find(&x, "a?b").len(), 1);
        assert_eq!(find(&x, "a*b").len(), 1);
    }

    #[test]
    fn duplicates_among_every_term() {
        let mut x = sample();
        let music = x.lookup(r"D:\Music").unwrap();
        let users = x.lookup(r"C:\Users").unwrap();
        x.push(music, b"Song.MP3", meta_file(1, 1));
        x.push(users, b"song.mp3", meta_file(1, 1));
        // The filter button's term is one of the search's terms: the twin in C:\Users isn't music in D:.
        let node = crate::search::Node::and(vec![parse("audio:", Mods::default()).unwrap(), parse(r"dupe: d:\music\", Mods::default()).unwrap()]);
        let mut v: Vec<String> = run(&x, &node).unwrap().iter().map(|e| x.path(e as u32)).collect();
        v.sort();
        assert_eq!(v, vec![r"D:\Music\Song.MP3", r"D:\Music\song.mp3"]);
        // "Not a duplicate" checked entry by entry, for a few candidates in a large index: must not wait for itself.
        let mut y = crate::index::Index::new();
        let r = y.add_root("C:", meta_dir());
        for i in 0..40_000u32 {
            y.push(r, format!("{i}.txt").as_bytes(), meta_file(1, 1));
        }
        for i in 0..100u32 {
            y.push(r, format!("twin{}.ini", i % 60).as_bytes(), meta_file(1, 1));
        }
        assert_eq!(find(&y, "ext:ini !dupe:").len(), 20);
    }

    #[test]
    fn folders_added_as_roots() {
        let mut x = crate::index::Index::new();
        let nas = x.add_root(r"\\nas\media", meta_dir());
        let movies = x.push(nas, b"Movies", meta_dir());
        x.push(movies, b"Heat.mkv", meta_file(1, 1));
        let photos = x.add_root(r"E:\Photos\2020", meta_dir());
        x.push(photos, b"a.jpg", meta_file(1, 1));
        let all = vec![r"E:\Photos\2020", r"E:\Photos\2020\a.jpg"];
        assert_eq!(find(&x, r"\\nas\media\movies"), vec![r"\\nas\media\Movies", r"\\nas\media\Movies\Heat.mkv"]);
        assert_eq!(find(&x, r"nas\media\").len(), 2);
        assert_eq!(find(&x, r"photos\2020"), all);
        assert_eq!(find(&x, r"photos\2020\"), vec![r"E:\Photos\2020\a.jpg"]);
        assert_eq!(find(&x, r"photos\"), all, "the text is in the root's own path");
        assert_eq!(find(&x, r"e:\photos\2020\a"), vec![r"E:\Photos\2020\a.jpg"]);
        assert_eq!(find(&x, r"wfn:e:\photos\2020"), vec![r"E:\Photos\2020"]);
        assert_eq!(find(&x, r"startwith:e:\photos\2020\a"), vec![r"E:\Photos\2020\a.jpg"]);
        // The same one entry at a time (after a selective first term) as over everything.
        assert_eq!(find(&x, r"*.mkv nas\media\movies"), vec![r"\\nas\media\Movies\Heat.mkv"]);
    }

    /// The same answers entry by entry (after a selective first term) as over everything at once.
    #[test]
    fn candidate_filtering_agrees_with_bulk() {
        let mut x = crate::index::Index::new();
        let r = x.add_root("C:", meta_dir());
        let users = x.push(r, b"Users", meta_dir());
        let docs = x.push(users, b"Docs", meta_dir());
        for i in 0..5000u64 {
            let parent = if i % 2 == 0 { docs } else { r };
            let name = format!("file{i}.{}", if i % 25 == 0 { "lnk" } else { "txt" });
            x.push(parent, name.as_bytes(), meta_file(i, i));
        }
        for q in [r"c:\users\ *.lnk", r"*.lnk c:\users\", r"*.lnk !docs\", "file1 ext:lnk", "ext:lnk size:<100 users\\"] {
            let node = parse(q, Mods::default()).unwrap();
            let c = compile(&x, &node).unwrap();
            let fast = run(&x, &node).unwrap();
            let slow = par_bits(x.len(), |e| one(&x, &c, e, &mut Vec::new()));
            let mut slow = slow;
            slow.and(&x.alive);
            assert_eq!(fast, slow, "{q}");
            assert!(fast.any(), "{q}");
        }
    }

    #[test]
    fn dead_entries_never_match() {
        let mut x = sample();
        let np = x.lookup(r"C:\Windows\System32").unwrap();
        x.kill(np);
        assert_eq!(find(&x, "note"), Vec::<String>::new());
        assert_eq!(find(&x, r"windows\"), vec![r"C:\Windows\win.ini"]);
    }

    #[test]
    fn many_entries_across_chunks() {
        let mut x = crate::index::Index::new();
        let r = x.add_root("C:", meta_dir());
        let mut want = 0;
        for i in 0..100_000u32 {
            let name = format!("file{i}_{}", if i % 997 == 0 { "MATCH" } else { "x" });
            if i % 997 == 0 {
                want += 1;
            }
            x.push(r, name.as_bytes(), meta_file(1, 1));
        }
        assert_eq!(find(&x, "match").len(), want);
        assert_eq!(find(&x, "*_match").len(), want);
        assert_eq!(find(&x, "regex:h$").len(), want);
        assert_eq!(find(&x, "file9999").len(), 11);
    }
}
