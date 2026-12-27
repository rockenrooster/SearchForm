//! Runs a parsed search over the index and returns the matching entries as a bit set.
//!
//! A search is first compiled (needles, regexes), then evaluated:
//! - Over all entries at once, in parallel chunks of 64-aligned entries (no two threads share a result word):
//!   - names: one SIMD scan per needle ([`Needle`]) over every different name (`index::names`); a match marks its
//!     name, the scan jumps to the next, and then the entries with the marked names are found. Regexes use the regex
//!     crate over the same bytes. The few names with letters that count as others (`letters`) are matched the way those
//!     are searched for.
//!   - paths: a text `a\b\c` is "a name ending in a, in it b, in that one starting with c": a scan per part, joined
//!     through parent links, then everything below a hit is marked. No paths are built. Wildcards go the same way.
//!   - sizes, dates, attributes: straight column scans.
//! - Entry by entry, for the later terms of an AND once the first (cheapest) term has left few candidates:
//!   `C:\Users\ *.lnk` scans names once for `.lnk` and checks the path of those few hundred hits only.

use rayon::prelude::*;
use regex::bytes::{Regex, RegexBuilder};

use super::simd::Needle;
use super::{Count, DateField, Leaf, Mods, Node, Of, Same, Text, TextKind};
use crate::index::names::List;
use crate::index::sort::{self, SortKey};
use crate::index::{ATTR_DIR, Bits, Index, Meta, NONE, filetime, letters, secs_from};

/// Entries per parallel chunk (a multiple of 64).
const CHUNK: usize = 1 << 15;

pub fn run(idx: &Index, node: &Node) -> Result<Bits, String> {
    let c = compile(idx, node)?;
    let mut b = bulk(idx, &c);
    b.and(&idx.alive);
    Ok(b)
}

/// How a name, or a full path, is matched: between a `\n` before it and one after it.
enum By {
    Any,
    /// A SIMD scan for these bytes, the first `.1` of them `\n` (the match's name starts that far in).
    Needle(Needle, usize),
    /// A regex; true: only right against one name at a time (`\A` and `\z`, or multi-line mode switched off).
    Regex(Regex, bool),
}

impl By {
    fn matches(&self, hay: &[u8]) -> bool {
        match self {
            By::Any => true,
            By::Needle(n, _) => n.find(hay, 0).is_some(),
            By::Regex(re, _) => re.is_match(&hay[1..hay.len() - 1]),
        }
    }

    fn cost(&self) -> u32 {
        match self {
            By::Any => 0,
            By::Needle(..) => 2,
            By::Regex(..) => 5,
        }
    }
}

/// A text matched against full paths.
struct PathTest {
    /// The text between its `\`s, each against one name in a row of the path. (None of them: only `whole` can tell.)
    parts: Vec<By>,
    /// Only a drive's or root's own name can be the first part.
    rooted: bool,
    /// The first part is the path's start; the last is its end, or (`inside`) something more has to follow it.
    starts: bool,
    ends: bool,
    inside: bool,
    /// All of it against one whole path.
    whole: By,
    /// See [`Mods::diacritics`].
    marks: bool,
}

/// Extensions to look for.
struct Exts {
    /// By their first byte (0: none, for files without one): long lists have few for each.
    by_first: Vec<Vec<Vec<u8>>>,
    /// Those with a dot in them (`tar.gz`).
    dotted: Vec<Vec<u8>>,
}

impl Exts {
    fn new(exts: &[String]) -> Exts {
        let mut x = Exts { by_first: vec![Vec::new(); 256], dotted: Vec::new() };
        for e in exts.iter().map(|e| e.as_bytes()) {
            let list = if e.contains(&b'.') { &mut x.dotted } else { &mut x.by_first[e.first().copied().unwrap_or(0) as usize] };
            list.push(e.to_vec());
        }
        x
    }

    #[inline]
    fn matches(&self, name: &[u8]) -> bool {
        let ext = sort::ext_of(name);
        let first = ext.first().map_or(0, u8::to_ascii_lowercase);
        let ends_with = |x: &Vec<u8>| name.len().checked_sub(x.len() + 1).is_some_and(|dot| name[dot] == b'.' && name[dot + 1..].eq_ignore_ascii_case(x));
        self.by_first[first as usize].iter().any(|x| x.eq_ignore_ascii_case(ext)) || self.dotted.iter().any(ends_with)
    }
}

enum Test {
    /// true: see [`Mods::diacritics`].
    Name(By, bool),
    /// The same for a file's name without its extension, and a folder's whole name.
    Stem(By, bool),
    Path(Box<PathTest>),
    Ext(Exts),
    Size(u64, u64),
    Date(DateField, u64, u64),
    Attr(u32, u32),
    Folder,
    File,
    /// Children of this entry (None: the folder isn't indexed).
    Parent(Option<u32>),
    /// The last: see [`Leaf::Len`].
    Len(u64, u64, bool),
    /// The last: roots that are folders, and how many folders there are above each on its drive.
    Depth(u64, u64, Vec<(u32, u32)>),
    Children(Count, u64, u64),
    /// These entries, worked out beforehand.
    Among(Bits),
    Empty,
    Root,
    /// Duplicates (true: what isn't one): found over a whole result set at once (the AND they are in, else everything),
    /// never per entry; inside OR or NOT they are the duplicates among all entries, worked out once.
    Dupe(Same, bool, std::sync::OnceLock<Bits>),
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
                Leaf::Text(t) => return compile_text(t),
                Leaf::Ext(exts) => (Test::Ext(Exts::new(exts)), 1),
                &Leaf::Size(lo, hi) => (Test::Size(lo, hi), 1),
                &Leaf::Date(f, lo, hi) => (Test::Date(f, lo, hi), 1),
                &Leaf::Attr(m, n) => (Test::Attr(m, n), 1),
                Leaf::Folder => (Test::Folder, 1),
                Leaf::File => (Test::File, 1),
                Leaf::Parent(p) => (Test::Parent(idx.lookup(p)), 0),
                Leaf::Under(p) => (Test::Among(under(idx, p)), 0),
                Leaf::In(x) => (Test::Among(within(idx, x, false)?), 0),
                Leaf::Below(x) => (Test::Among(within(idx, x, true)?), 0),
                &Leaf::Len(lo, hi, path) => (Test::Len(lo, hi, path), if path { 8 } else { 1 }),
                &Leaf::Depth(lo, hi) => {
                    let folders = idx.roots.iter().filter(|r| r.path.contains('\\'));
                    (Test::Depth(lo, hi, folders.map(|r| (r.entry, r.path.trim_start_matches('\\').matches('\\').count() as u32)).collect()), 3)
                }
                &Leaf::Children(what, lo, hi) => (Test::Children(what, lo, hi), 3),
                Leaf::Child(x) => {
                    let mut folders = Bits::new(idx.len());
                    run(idx, x)?.iter().map(|e| idx.parent[e]).filter(|&p| p != NONE).for_each(|p| folders.set(p as usize));
                    (Test::Among(folders), 0)
                }
                Leaf::Empty => (Test::Empty, 1),
                Leaf::Root => (Test::Root, 0),
                &Leaf::Dupe(same, unique) => (Test::Dupe(same, unique, std::sync::OnceLock::new()), 50),
            };
            Compiled::Leaf(test, cost)
        }
    })
}

/// Everything in the folder `path` and in those in it.
fn under(idx: &Index, path: &str) -> Bits {
    let (mut tops, mut found) = (Bits::new(idx.len()), Bits::new(idx.len()));
    idx.lookup(path).into_iter().for_each(|e| tops.set(e as usize));
    // (A folder added on its own can be in one that isn't in the index.)
    let folder = path.replace('/', "\\").to_lowercase() + "\\";
    for r in idx.roots.iter().filter(|r| folder.len() > 1 && r.path.to_lowercase().starts_with(&folder)) {
        tops.set(r.entry as usize);
        found.set(r.entry as usize);
    }
    idx.mark_below(&tops, &mut found);
    found
}

/// What is directly in the folders that match `x`, or (`deep`) everything below them.
fn within(idx: &Index, x: &Node, deep: bool) -> Result<Bits, String> {
    let mut tops = run(idx, x)?;
    let mut found = Bits::new(idx.len());
    // A root that is a folder (`E:\Photos\2020`) is one entry, with its whole path for a name: it and the folders it is in
    // are asked about in an index of their own.
    for r in idx.roots.iter().filter(|r| r.path.contains('\\') && idx.is_alive(r.entry)) {
        let mut own = Index::new();
        let first = r.path.len() - r.path.trim_start_matches('\\').len();
        let end = r.path[first..].find('\\').map_or(r.path.len(), |i| first + i);
        let dir = Meta { attr: ATTR_DIR, ..Meta::default() };
        let mut path = vec![own.add_root(&r.path[..end], dir)];
        for name in r.path[end..].split('\\').skip(1) {
            path.push(own.push(path[path.len() - 1], name.as_bytes(), dir));
        }
        let hits = run(&own, x)?;
        let hit: Vec<bool> = path.iter().map(|&e| hits.get(e as usize)).collect();
        let (itself, above) = hit.split_last().unwrap();
        tops.put(r.entry as usize, *itself);
        if if deep { above.contains(&true) } else { above.last() == Some(&true) } {
            found.set(r.entry as usize);
            if deep {
                tops.set(r.entry as usize);
            }
        }
    }
    if deep {
        idx.mark_below(&tops, &mut found);
    } else if tops.iter().nth(1000).is_none() {
        tops.iter().flat_map(|p| idx.children(p as u32)).for_each(|c| found.set(c as usize));
    } else {
        found.or(&par_bits(idx.len(), |e| idx.parent[e] != NONE && tops.get(idx.parent[e] as usize)));
    }
    Ok(found)
}

/// The regular expressions for names among a search's terms, to show what of a name they match.
pub fn regexes(terms: &[Text]) -> Vec<Regex> {
    terms.iter().filter(|t| t.mods.regex && !t.mods.path).filter_map(|t| regex(&t.text, t.mods.case, true).ok()).collect()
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

/// Wildcards to a regex body: `*` any run, `?` one character (never a `\n`, so never crossing names; in a path, never
/// a `\` either, but `**` runs over them). In bytes, so that a name with an unpaired surrogate (valid on NTFS, not
/// UTF-8) matches too.
fn wildcard_body(text: &str, path: bool) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let mut n = c.len_utf8();
        match c {
            '*' => {
                n = rest.len() - rest.trim_start_matches('*').len();
                out.push_str(if path && n == 1 { r"(?-u:[^\n\\])*" } else { r"(?-u:[^\n])*" });
            }
            '?' => out.push_str(r"(?-u:[\x00-\x09\x0B-\x5B\x5D-\x7F]|[\xC2-\xF4][\x80-\xBF]{1,3})"),
            c => out.push_str(&regex::escape(c.encode_utf8(&mut [0; 4]))),
        }
        rest = &rest[n..];
    }
    out
}

/// What finds `text` in a name (or a path), with its wildcards if `wild`: from the start and to the end as asked; where
/// not, with whole words (or a word's start or end), only where one starts or ends (which `(2019)` does by itself; `_` is no
/// part of one).
fn matcher(text: &str, wild: bool, mut start: bool, mut end: bool, m: Mods) -> Result<By, String> {
    if m.regex {
        let single = ["\\A", "\\z", "(?-m"].iter().any(|x| text.contains(x));
        return Ok(By::Regex(regex(text, m.case, true)?, single));
    }
    let mut core = text;
    if wild {
        // `*.mp3`, `abc*`, `*abc*`: really "ends with", "starts with", "contains": a needle, not a regex.
        core = text.trim_start_matches('*');
        start &= core.len() == text.len();
        let open = core.trim_end_matches('*');
        end &= open.len() == core.len();
        core = open;
    }
    if core.is_empty() && !(start && end) {
        return Ok(By::Any);
    }
    let word = |on: bool, c: Option<char>| (on || m.whole_word) && !wild && c.is_some_and(char::is_alphanumeric);
    let (first, last) = (!start && word(m.prefix, core.chars().next()), !end && word(m.suffix, core.chars().last()));
    if core.contains(['*', '?']) || (!m.case && needs_unicode_fold(core)) {
        let body = if wild { wildcard_body(core, false) } else { regex::escape(core) };
        let before = if start { "^" } else if first { r"(?:^|[^\p{L}\p{N}\n])" } else { "" };
        let after = if end { "$" } else if last { r"(?:$|[^\p{L}\p{N}\n])" } else { "" };
        return Ok(By::Regex(regex(&format!("{before}{body}{after}"), m.case, true)?, false));
    }
    let bytes = format!("{}{core}{}", if start { "\n" } else { "" }, if end { "\n" } else { "" });
    Ok(By::Needle(Needle::new(bytes.as_bytes(), m.case).at_words(first, last), start as usize))
}

fn compile_text(t: &Text) -> Result<Compiled, String> {
    let mut m = t.mods;
    let marks = m.diacritics || m.regex;
    let mut text = if marks { t.text.clone() } else { letters::plain_text(&t.text) };
    let mut wild = t.has_wildcards();
    // A text with wildcards is all of the name.
    let (mut starts, mut ends) = match t.kind {
        TextKind::Contains => (wild || m.whole_name, wild || m.whole_name),
        TextKind::StartsWith => (true, !wild && m.whole_name),
        TextKind::EndsWith => (!wild && m.whole_name, true),
    };
    if !t.on_path() {
        let by = matcher(&text, wild, starts, ends, m)?;
        let cost = by.cost();
        return Ok(Compiled::Leaf(if t.of == Of::Stem { Test::Stem(by, marks) } else { Test::Name(by, marks) }, cost));
    }
    let path = |parts: Vec<By>, rooted, starts, ends, inside, whole| {
        let cost = match parts.iter().map(By::cost).max() {
            None => 8,
            Some(_) if rooted => 0, // (walked down from there)
            Some(most) => 4 + most / 2,
        };
        Compiled::Leaf(Test::Path(Box::new(PathTest { parts, rooted, starts, ends, inside, whole, marks })), cost)
    };
    if m.regex {
        return Ok(path(Vec::new(), false, false, false, false, By::Regex(regex(&text, m.case, false)?, true)));
    }
    text = text.replace('/', "\\");
    if text.as_bytes().get(1) == Some(&b':') {
        text[..1].make_ascii_uppercase(); // a drive's letter, also with `case:`
    }
    if wild && t.kind == TextKind::Contains {
        starts = false; // at any name in the path, not only its first
        let core = text.trim_matches('*');
        if text.starts_with('*') && text.ends_with('*') && !core.contains(['*', '?', '\\']) {
            if core.is_empty() {
                return Ok(Compiled::All);
            }
            (text, wild, ends) = (core.to_string(), false, false); // `*text*`: anywhere in the path
            (m.whole_word, m.prefix, m.suffix) = (false, false, false);
        }
    }
    let at_name = wild && t.kind != TextKind::EndsWith;
    // `folder\` and `folder\**` are what is in it.
    if wild && text.ends_with(r"\**") {
        text.truncate(text.len() - 2);
    }
    let inside = text.ends_with('\\') && (wild || !ends);
    ends &= !inside;
    let whole = if wild {
        let before = if starts { "^" } else if at_name && !text.starts_with('\\') { r"(?:^|\\)" } else { "" };
        By::Regex(regex(&format!("{before}{}{}", wildcard_body(&text, true), if ends { "$" } else { "" }), m.case, false)?, true)
    } else {
        matcher(&text, false, starts, ends, m)?
    };
    if wild && text.contains("**") {
        // It runs over several names: each path has to be looked at whole (if the text ends in part of a name, only
        // those of the entries whose names end so).
        let last = text.rfind('\\').map_or(0, |i| i + 1).max(text.rfind("**").map_or(0, |i| i + 2));
        let all = path(Vec::new(), false, starts, ends, inside, whole);
        if !ends || last == text.len() {
            return Ok(all);
        }
        let by = matcher(&text[last..], true, false, true, m)?;
        let cost = by.cost();
        return Ok(Compiled::And(vec![Compiled::Leaf(Test::Name(by, marks), cost), all]));
    }
    let mut segs: Vec<&str> = text.split('\\').collect();
    if inside {
        segs.pop();
    }
    let k = segs.len() - 1;
    let part = |(i, seg): (usize, &&str)| matcher(seg, wild, i > 0 || starts || (at_name && !seg.is_empty()), i < k || ends || inside, m);
    let parts = segs.iter().enumerate().map(part).collect::<Result<_, _>>()?;
    Ok(path(parts, starts || segs[0].contains(':'), starts, ends, inside, whole))
}

#[inline]
fn date_in(secs: u32, lo: u64, hi: u64) -> bool {
    let t = filetime(secs);
    t >= lo && t < hi
}

#[inline]
fn attr_has(a: u32, must: u32, not: u32) -> bool {
    a & must == must && a & not == 0
}

/// `marks`: see [`Mods::diacritics`].
fn name_matches(idx: &Index, by: &By, marks: bool, e: usize) -> bool {
    let (list, i) = idx.names.place(e);
    by.matches(searched(list, i, marks))
}

/// A name of a list the way it is searched for.
fn searched(list: &List, i: usize, marks: bool) -> &[u8] {
    let hay = list.hay(i);
    if marks || hay.is_ascii() { hay } else { list.plain.of(i as u32).unwrap_or(hay) }
}

/// The length of a name or path as Windows counts: in UTF-16 units, of which an emoji (four bytes here) has two.
fn units(s: &[u8]) -> u64 {
    if s.is_ascii() {
        return s.len() as u64;
    }
    s.iter().map(|&b| (b & 0xC0 != 0x80) as u64 + (b >= 0xF0) as u64).sum()
}

/// A name, with its `\n` before and after it, without its extension (in `buf`, if it has one).
fn stem<'a>(hay: &'a [u8], buf: &'a mut Vec<u8>) -> &'a [u8] {
    let Some(dot) = memchr::memrchr(b'.', hay) else { return hay };
    buf.clear();
    buf.extend_from_slice(&hay[..dot]);
    buf.push(b'\n');
    buf
}

/// The entry's path in `buf`, with a `\n` before and after it like a name.
fn path_hay<'a>(idx: &Index, e: usize, buf: &'a mut Vec<u8>) -> &'a [u8] {
    buf.clear();
    buf.push(b'\n');
    idx.path_into(e as u32, buf);
    buf.push(b'\n');
    buf
}

/// One entry against one test.
fn test(idx: &Index, t: &Test, e: usize, buf: &mut Vec<u8>) -> bool {
    match t {
        Test::Name(by, marks) => name_matches(idx, by, *marks, e),
        Test::Stem(by, marks) if idx.is_dir(e as u32) => name_matches(idx, by, *marks, e),
        Test::Stem(by, marks) => {
            let (list, i) = idx.names.place(e);
            by.matches(stem(searched(list, i, *marks), buf))
        }
        Test::Path(p) if p.marks => p.whole.matches(path_hay(idx, e, buf)),
        Test::Path(p) => {
            let hay = path_hay(idx, e, buf);
            p.whole.matches(letters::plain(hay).as_deref().unwrap_or(hay))
        }
        Test::Ext(exts) => !idx.is_dir(e as u32) && exts.matches(idx.name(e as u32)),
        // Folders by their total size, as Everything does with folder sizes indexed.
        &Test::Size(lo, hi) => (lo..=hi).contains(&idx.size(e as u32)),
        &Test::Date(f, lo, hi) => {
            let t = match f {
                DateField::Modified => idx.mtime[e],
                DateField::Created => idx.ctime[e],
            };
            date_in(t, lo, hi)
        }
        &Test::Attr(must, not) => attr_has(idx.attr(e as u32), must, not),
        Test::Folder => idx.is_dir(e as u32),
        Test::File => !idx.is_dir(e as u32),
        &Test::Parent(p) => p.is_some_and(|p| idx.parent[e] == p),
        &Test::Len(lo, hi, path) => {
            (lo..=hi).contains(&if path { units(path_hay(idx, e, buf)) - 2 } else { units(idx.name(e as u32)) })
        }
        Test::Depth(lo, hi, folders) => {
            let (d, root) = idx.depth(e as u32);
            let above = folders.iter().find(|f| f.0 == root).map_or(0, |f| f.1);
            (*lo..=*hi).contains(&((d + above) as u64))
        }
        &Test::Children(what, lo, hi) => {
            let counts = |c: &u32| what == Count::All || (what == Count::Folders) == idx.is_dir(*c);
            idx.is_dir(e as u32) && (lo..=hi).contains(&(idx.children(e as u32).filter(counts).count() as u64))
        }
        Test::Among(b) => b.get(e),
        Test::Empty => idx.is_dir(e as u32) && !idx.has_children(e as u32),
        Test::Root => idx.parent[e] == NONE,
        Test::Dupe(same, unique, all) => all.get_or_init(|| twins(idx, &idx.alive, *same, *unique)).get(e),
    }
}

/// The duplicates among `hits`, or those that aren't.
fn twins(idx: &Index, hits: &Bits, same: Same, unique: bool) -> Bits {
    let mut found = dupes_within(idx, hits, same);
    if unique {
        found.not();
        found.and(hits);
        found.and(&idx.alive);
    }
    found
}

/// The entries of `hits` that share all of this with another entry of `hits`, folders apart from files: equal names (or
/// sizes...) sit next to each other in their order, so one pass over the hits in that order finds them.
pub fn dupes_within(idx: &Index, hits: &Bits, d: Same) -> Bits {
    let ext = |e: u32| if idx.is_dir(e) { &b""[..] } else { sort::ext_of(idx.name(e)) };
    let (key, same): (SortKey, &(dyn Fn(u32, u32) -> bool + Sync)) = match d {
        Same { name: true, .. } => (SortKey::Name, &|a, b| crate::index::eq_fold(idx.name(a), idx.name(b))),
        Same { size: true, .. } => (SortKey::Size, &|a, b| idx.size(a) == idx.size(b)),
        Same { modified: true, .. } => (SortKey::Mtime, &|a, b| idx.mtime[a as usize] == idx.mtime[b as usize]),
        Same { created: true, .. } => (SortKey::Ctime, &|a, b| idx.ctime[a as usize] == idx.ctime[b as usize]),
        Same { ext: true, .. } => (SortKey::Ext, &|a, b| crate::index::eq_fold(ext(a), ext(b))),
        _ => (SortKey::Attr, &|a, b| idx.attr(a) == idx.attr(b)),
    };
    let alone = [d.name, d.size, d.modified, d.created, d.attr, d.ext].iter().filter(|&&on| on).count() == 1;
    let mut hits = hits.clone();
    hits.and(&idx.alive);
    let ids = sort::ordered(idx, &hits, key, false);
    let at = |i| ids.get(i).unwrap();
    let find = |part: usize| {
        let mut found = Vec::new();
        let (mut i, end) = (part * CHUNK, ((part + 1) * CHUNK).min(ids.len()));
        while i > 0 && i < end && same(at(i - 1), at(i)) {
            i += 1; // (a group is found in the part it starts in)
        }
        while i < end {
            let mut j = i + 1;
            while j < ids.len() && same(at(i), at(j)) {
                j += 1;
            }
            if j - i > 1 && alone {
                for dirs in [false, true] {
                    let group = || (i..j).map(at).filter(|&e| idx.is_dir(e) == dirs);
                    if group().nth(1).is_some() {
                        found.extend(group());
                    }
                }
            } else if j - i > 1 {
                same_besides(idx, d, (i..j).map(at), &mut found);
            }
            i = j;
        }
        found
    };
    let found: Vec<Vec<u32>> = (0..ids.len().div_ceil(CHUNK)).into_par_iter().map(find).collect();
    let mut out = Bits::new(idx.len());
    found.iter().flatten().for_each(|&e| out.set(e as usize));
    out
}

/// Those of a group with one thing in common that have the others of `d` in common too. (Apart: a search for one property
/// goes through millions of groups, and has no use for this.)
#[inline(never)]
fn same_besides(idx: &Index, d: Same, group: impl Iterator<Item = u32>, found: &mut Vec<u32>) {
    let one = |on: bool, v: u64| if on { v } else { 0 };
    let besides = |e: u32| {
        let i = e as usize;
        let numbers = [idx.is_dir(e) as u64, one(d.size, idx.size(e)), one(d.modified, idx.mtime[i] as u64), one(d.created, idx.ctime[i] as u64), one(d.attr, idx.attr(e) as u64)];
        // (The same name has the same extension.)
        let ext = if d.ext && !d.name && !idx.is_dir(e) { crate::index::wtf8_lossy(sort::ext_of(idx.name(e))).to_lowercase() } else { String::new() };
        (numbers, ext)
    };
    let mut group: Vec<_> = group.map(|e| (besides(e), e)).collect();
    group.sort_unstable();
    group.chunk_by(|a, b| a.0 == b.0).filter(|twins| twins.len() > 1).for_each(|twins| found.extend(twins.iter().map(|t| t.1)));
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
        Compiled::Leaf(Test::Dupe(same, unique, all), _) => {
            all.get_or_init(|| twins(idx, &idx.alive, *same, *unique));
        }
        Compiled::Not(x) => prepare(idx, x),
        Compiled::And(v) | Compiled::Or(v) => v.iter().for_each(|x| prepare(idx, x)),
        _ => {}
    }
}

/// Keeps the entries in `bits` that pass `keep`, asking for each one (in parallel).
fn retain(bits: &mut Bits, keep: impl Fn(usize) -> bool + Sync) {
    retain_with(bits, |e, _| keep(e));
}

/// [`retain`] with a buffer for the paths `keep` may build.
fn retain_with(bits: &mut Bits, keep: impl Fn(usize, &mut Vec<u8>) -> bool + Sync) {
    bits.words_mut().par_chunks_mut(CHUNK / 64).enumerate().for_each(|(ci, words)| {
        let mut buf = Vec::new();
        for (wi, w) in words.iter_mut().enumerate() {
            let mut bits = *w;
            while bits != 0 {
                let b = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if !keep(ci * CHUNK + wi * 64 + b, &mut buf) {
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
            let dupes: Vec<(Same, bool)> = order.iter().filter_map(|c| if let Compiled::Leaf(Test::Dupe(same, unique, _), _) = c { Some((*same, *unique)) } else { None }).collect();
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
                        if left < n / one_in(it) {
                            prepare(idx, it);
                            retain_with(a, |e, buf| one(idx, it, e, buf));
                        } else {
                            a.and(&bulk(idx, it));
                        }
                    }
                }
            }
            let mut acc = acc.unwrap_or_else(|| Bits::ones(n));
            for (same, unique) in dupes {
                acc = twins(idx, &acc, same, unique);
            }
            acc
        }
    }
}

/// Checking up to one in this many entries on their own is faster than finding all that pass (measured).
fn one_in(c: &Compiled) -> usize {
    match c {
        Compiled::Leaf(Test::Path(p), _) if p.rooted => usize::MAX,
        Compiled::Leaf(Test::Path(p), _) if !p.parts.is_empty() => 128,
        Compiled::Leaf(Test::Path(_) | Test::Len(_, _, true), _) => 1, // (nothing but looking at each path)
        Compiled::Not(x) => one_in(x),
        Compiled::And(v) | Compiled::Or(v) => v.iter().map(one_in).min().unwrap_or(32),
        _ => 32,
    }
}

fn bulk_test(idx: &Index, t: &Test) -> Bits {
    let n = idx.len();
    match t {
        Test::Name(by, marks) => scan_names(idx, by, *marks),
        Test::Path(p) if !p.parts.is_empty() => scan_paths(idx, p),
        Test::Among(b) => b.clone(),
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
        &Test::Dupe(same, unique, _) => twins(idx, &idx.alive, same, unique),
        Test::Stem(by, marks) => {
            // Each name as a folder's and as a file's.
            let stems = |list: &List| par_bits(list.len(), |i| by.matches(stem(searched(list, i, *marks), &mut Vec::new())));
            let (dirs, mut files) = (idx.with_attr(|a| a & ATTR_DIR != 0), idx.names.spread(&stems(&idx.names.uniq), &stems(&idx.names.tail)));
            files.and_not(&dirs);
            let mut found = scan_names(idx, by, *marks);
            found.and(&dirs);
            found.or(&files);
            found
        }
        &Test::Size(lo, hi) => idx.with_size(lo, hi),
        &Test::Date(field, lo, hi) => {
            let (from, to) = (secs_from(lo), secs_from(hi).min(1 << 32));
            if from >= to {
                return Bits::new(n);
            }
            let (from, more) = (from as u32, (to - 1 - from) as u32);
            Bits::of(if field == DateField::Modified { &idx.mtime } else { &idx.ctime }, |s| s.wrapping_sub(from) <= more)
        }
        &Test::Attr(must, not) => idx.with_attr(|a| attr_has(a, must, not)),
        Test::Folder => idx.with_attr(|a| a & ATTR_DIR != 0),
        Test::File => idx.with_attr(|a| a & ATTR_DIR == 0),
        Test::Ext(exts) => {
            let mut b = by_names(idx, |name| exts.matches(name));
            retain(&mut b, |e| !idx.is_dir(e as u32));
            b
        }
        &Test::Len(lo, hi, false) => by_names(idx, |name| (lo..=hi).contains(&units(name))),
        other => {
            let folders = matches!(other, Test::Children(..) | Test::Empty); // (are all these are about)
            let mut all = if folders { bulk_test(idx, &Test::Folder) } else { Bits::ones(n) };
            retain_with(&mut all, |e, buf| test(idx, other, e, buf));
            all
        }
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

/// The entries whose names match.
fn scan_names(idx: &Index, by: &By, marks: bool) -> Bits {
    let scan = |list: &List| {
        let mut bits = match by {
            By::Any => Bits::ones(list.len()),
            By::Needle(needle, lead) => scan_needle(list, needle, *lead),
            By::Regex(re, false) => scan_regex(list, re),
            By::Regex(re, true) => par_bits(list.len(), |i| re.is_match(list.get(i))),
        };
        if !marks {
            // Names with letters that count as others are matched the way they are searched for.
            let ids = list.plain.ids();
            let found: Vec<bool> = (0..ids.len()).into_par_iter().with_min_len(1024).map(|k| by.matches(list.plain.hay(k))).collect();
            ids.iter().zip(found).for_each(|(&i, found)| bits.put(i as usize, found));
        }
        bits
    };
    if matches!(by, By::Any) {
        return Bits::ones(idx.len());
    }
    idx.names.spread(&scan(&idx.names.uniq), &scan(&idx.names.tail))
}

/// The entries whose names pass `f`, asked once for each different one.
fn by_names(idx: &Index, f: impl Fn(&[u8]) -> bool + Sync) -> Bits {
    let pass = |list: &List| par_bits(list.len(), |i| f(list.get(i)));
    idx.names.spread(&pass(&idx.names.uniq), &pass(&idx.names.tail))
}

/// The bytes of the names `a..b`: from the `\n` before the first through the `\n` after the last.
fn chunk_hay(list: &List, a: usize, b: usize) -> (usize, &[u8]) {
    let start = list.off(a) - 1;
    (start, &list.bytes[start..list.off(b)])
}

/// The name in `i..end` that holds byte `q` (galloping from `i`).
#[inline]
fn advance(list: &List, mut i: usize, end: usize, q: usize) -> usize {
    let at = &list.at;
    let mut step = 1;
    while i + step < end && at[i + step] as usize <= q {
        i += step;
        step *= 2;
    }
    // Now at[i] <= q, and the answer is below i + step.
    let hi = (i + step).min(end);
    i + at[i..hi].partition_point(|&o| o as usize <= q) - 1
}

/// The names of a list with the needle in them.
fn scan_needle(list: &List, needle: &Needle, lead: usize) -> Bits {
    let n = list.len();
    let mut bits = Bits::new(n);
    bits.words_mut().par_chunks_mut(CHUNK / 64).enumerate().for_each(|(ci, words)| {
        let a = ci * CHUNK;
        let b = (a + CHUNK).min(n);
        let (start, hay) = chunk_hay(list, a, b);
        let mut pos = 0;
        let mut i = a;
        while let Some(p) = needle.find(hay, pos) {
            i = advance(list, i, b, start + p + lead);
            let rel = i - a;
            words[rel / 64] |= 1 << (rel % 64);
            // On to the next name: its leading '\n' is where a match for it could start.
            pos = list.off(i + 1) - 1 - start;
        }
    });
    bits
}

fn scan_regex(list: &List, re: &Regex) -> Bits {
    let n = list.len();
    let mut bits = Bits::new(n);
    bits.words_mut().par_chunks_mut(CHUNK / 64).enumerate().for_each(|(ci, words)| {
        let a = ci * CHUNK;
        let b = (a + CHUNK).min(n);
        let (start, hay) = chunk_hay(list, a, b);
        let mut set = |i: usize| {
            let rel = i - a;
            words[rel / 64] |= 1 << (rel % 64);
        };
        let mut pos = 1; // just after the leading '\n'
        let mut i = a;
        while pos < hay.len() {
            let Some(m) = re.find_at(hay, pos) else { break };
            let (s, end) = (m.start(), m.end());
            if s >= hay.len() {
                break; // an empty match after the last name's '\n' is no name of this chunk
            }
            let first = advance(list, i, b, start + s.max(1));
            if hay[s..end].contains(&b'\n') {
                // The match crossed names (a regex with \s, \n...): check each name it spans on its own.
                let last = advance(list, first, b, start + end.max(1) - 1);
                for x in first..=last {
                    if re.is_match(list.get(x)) {
                        set(x);
                    }
                }
                i = last;
            } else {
                set(first);
                i = first;
            }
            pos = list.off(i + 1) - start; // the start of the next name
        }
    });
    bits
}

/// The entries whose full paths match, part by part.
fn scan_paths(idx: &Index, t: &PathTest) -> Bits {
    let n = idx.len();
    let k = t.parts.len() - 1;
    // Roots that are folders (`E:\Photos`, `\\nas\media`) are one entry with several names in its own: the parts are
    // matched against those here.
    let split = |path: &str| -> Vec<Vec<u8>> {
        let path = if t.marks { path.to_string() } else { letters::plain_text(path) };
        path.split('\\').map(|name| format!("\n{name}\n").into_bytes()).collect()
    };
    let folders: Vec<(usize, Vec<Vec<u8>>)> =
        idx.roots.iter().filter(|r| r.path.contains('\\') && idx.is_alive(r.entry)).map(|r| (r.entry as usize, split(&r.path))).collect();
    // Do the parts up to `i` match these names, in a row from the one at `at` on?
    let row = |names: &[Vec<u8>], at: usize, i: usize| (at == 0 || !t.starts) && (0..=i).all(|j| t.parts[j].matches(&names[at + j]));
    // Hits of part `i`, each on an entry whose folder is a hit of part `i - 1`.
    let mut hits = Bits::new(n);
    for (i, part) in t.parts.iter().enumerate() {
        const FEW: usize = 64;
        let mut now = if i == 0 && t.rooted {
            let mut b = Bits::new(n);
            idx.roots.iter().map(|r| r.entry as usize).filter(|&e| name_matches(idx, part, t.marks, e)).for_each(|e| b.set(e));
            b
        } else if i > 0 && hits.iter().nth(FEW).is_none() {
            // Few folders so far: what is in them, instead of every name.
            let mut b = Bits::new(n);
            let inside = hits.iter().flat_map(|p| idx.children(p as u32)).map(|c| c as usize);
            inside.filter(|&c| name_matches(idx, part, t.marks, c)).for_each(|c| b.set(c));
            b
        } else {
            let mut b = scan_names(idx, part, t.marks);
            if i > 0 {
                retain(&mut b, |e| idx.parent[e] != NONE && hits.get(idx.parent[e] as usize));
            }
            b
        };
        for (e, names) in &folders {
            if names.len() > i && row(names, names.len() - 1 - i, i) { now.set(*e) } else { now.clear(*e) }
        }
        hits = now;
        if !hits.any() && folders.is_empty() {
            return hits;
        }
    }
    if t.ends {
        return hits; // the path ends at the hit itself: nothing below it matches
    }
    // Everything below a hit has the text in its path too.
    let mut found = if t.inside { Bits::new(n) } else { hits.clone() };
    for (e, names) in &folders {
        // (A root's own path can hold it with more to follow.)
        if (0..names.len()).any(|at| at + k + (t.inside as usize) < names.len() && row(names, at, k)) {
            found.set(*e);
            hits.set(*e);
        }
    }
    idx.mark_below(&hits, &mut found);
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::tests::*;
    use crate::search::{Mods, parse};

    /// What a search finds, by path; the same as in the index laid out by a compaction.
    fn find(idx: &Index, q: &str) -> Vec<String> {
        let node = parse(q, Mods::default()).unwrap();
        let paths = |idx: &Index| {
            let mut v: Vec<String> = run(idx, &node).unwrap().iter().map(|e| idx.path(e as u32)).collect();
            v.sort();
            v
        };
        let v = paths(idx);
        assert_eq!(v, paths(&idx.compacted()), "{q} after a compaction");
        v
    }

    /// Random changes to two indexes, one of them laid out anew (and saved and loaded) every now and then: they stay the
    /// same to every search, in every order.
    #[test]
    fn a_base_and_a_tail_are_one_index() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut below = |n: usize| {
            seed ^= seed >> 12;
            seed ^= seed << 25;
            seed ^= seed >> 27;
            (seed.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n.max(1)
        };
        const NAMES: [&str; 14] = ["q.longextension2", "p.LongExtension1", "a", "A", "src", "Src", "index.js", "__init__.py", "\u{fc}ber.txt", "x y", ".git", "b.tar.gz", "IMG.JPG", "\u{65e5}\u{672c}"];
        let (mut plain, mut laid) = (Index::new(), Index::new());
        for root in ["C:", r"E:\Photos\2020", "D:"] {
            plain.add_root(root, meta_dir());
            laid.add_root(root, meta_dir());
        }
        let path_of = |x: &Index, e: u32| x.path(e);
        for step in 0..1000 {
            let live: Vec<u32> = plain.alive.iter().map(|e| e as u32).collect();
            let dirs: Vec<u32> = live.iter().copied().filter(|&e| plain.is_dir(e)).collect();
            // (Folders of the same path in both; two of one name in a folder are told apart by nothing, so there are none.)
            let dir = dirs[below(dirs.len())];
            let twin = laid.lookup(&path_of(&plain, dir)).unwrap();
            let name = if below(3) == 0 { format!("{}{}", NAMES[below(14)], below(20)) } else { NAMES[below(14)].to_string() };
            let taken = |x: &Index, d: u32| x.children(d).any(|c| wtf8(x, c).eq_ignore_ascii_case(&name));
            match below(10) {
                0..=6 if !taken(&plain, dir) => {
                    let size = if below(30) == 0 { 5 << 30 } else { below(9) as u64 * 1000 };
                    let meta = if below(4) == 0 { meta_dir() } else { meta_file(size, below(500) as u64) };
                    plain.push(dir, name.as_bytes(), meta);
                    laid.push(twin, name.as_bytes(), meta);
                }
                7 if plain.parent[dir as usize] != NONE && below(3) == 0 => {
                    plain.kill(dir);
                    laid.kill(twin);
                }
                8 => {
                    let files: Vec<u32> = live.iter().copied().filter(|&e| !plain.is_dir(e)).collect();
                    if let Some(&f) = files.get(below(files.len())) {
                        let g = laid.lookup(&path_of(&plain, f)).unwrap();
                        if below(2) == 0 {
                            let meta = meta_file(below(9) as u64 * 1000, below(500) as u64 + 1);
                            plain.set_meta(f, meta);
                            laid.set_meta(g, meta);
                        } else {
                            plain.kill(f);
                            laid.kill(g);
                        }
                    }
                }
                _ => {}
            }
            if below(150) == 0 {
                laid.compact();
                assert_eq!((laid.names.base(), laid.len()), (plain.live, plain.live));
            }
            if below(300) == 0 {
                laid = crate::index::store::tests::reloaded(&laid);
            }
            if step % 50 != 49 {
                continue;
            }
            let orders = sort::build(&laid, &[SortKey::Size, SortKey::Mtime]);
            laid.sorts.install(orders);
            assert_eq!(plain.live, laid.live);
            let roots = |x: &Index| x.roots.iter().map(|r| (r.path.clone(), x.size(r.entry), x.below(r.entry).len())).collect::<std::collections::BTreeSet<_>>();
            assert_eq!(roots(&plain), roots(&laid));
            for q in [
                "", "a", "src", "case:Src", "uber", "index.js", "*.txt", "x?y", "ext:gz;jpg", "ext:", "regex:^[ax]", "!a", r"src\", r"c:\", r"photos\2020\", r"\src\a", r"s*\*.js",
                r"c:\**\a*", "empty:", "child:index.js", "childcount:>2", "dupe:", "len:1", "depth:2", "size:>3kb", "ww:x", "root:", "folder: src", "path:git", r"src\ index a|b",
                "dm:<1970", "dm:>=1970", "dc:1970-1-1", "size:<1kb", "size:>4gb", "size:5gb", "size:", "attrib:d", "!folder:", "file:", r"c:\src\a", r"c:\ a", r"d:\s*\", r"startwith:c:\src",
                r"a c:\src\|d:\", r"!c:\ index", "sizedupe: a", "len:>9", r"e:\photos\2020\a", "regex:c.*src.*js$", r"path:a\src",
                "stem:src", "stem:a*", "case:stem:Src|stem:uber", "wfn:stem:index", "regex:stem:^.$", "name:a", "parentname:src", "wfn:parentname:a", "ancestorname:sr", "ancestorname:photos", "parentname:2020",
                r"location:c:\src", "loc:photos", "location:git a", r"location:s*\a", r"ancestor:c:\src", "ancestor:e:/photos", "!ancestor:c: a", "prefix:de", "suffix:ex", "prefix:sr suffix:c", "unique:", "unique: a",
                "dupe:name;size", "dupe:ext;size a", "dupe:dm;ext", "unique:size;dm", "unique:|src",
            ] {
                let node = parse(q, Mods::default()).unwrap();
                let hits = |x: &Index| {
                    let hits = run(x, &node).unwrap();
                    // The same as asking for each entry.
                    if !q.contains("dupe:") && !q.contains("unique: ") {
                        let c = compile(x, &node).unwrap();
                        prepare(x, &c);
                        let mut slow = par_bits(x.len(), |e| one(x, &c, e, &mut Vec::new()));
                        slow.and(&x.alive);
                        assert_eq!(hits, slow, "{q} at {step}");
                    }
                    hits
                };
                let (a, b) = (hits(&plain), hits(&laid));
                for key in SortKey::ALL {
                    // Equal keys go by id, which isn't the same in both: those are compared as sets.
                    let list = |x: &Index, h: &Bits| sort::ordered(x, h, key, false).iter().map(|e| (key_of(x, key, e), x.path(e))).collect::<Vec<_>>();
                    let (mut a, mut b) = (list(&plain, &a), list(&laid, &b));
                    assert!(a.iter().map(|x| &x.0).eq(b.iter().map(|x| &x.0)), "{q} by {key:?} at {step}");
                    a.sort();
                    b.sort();
                    assert_eq!(a, b, "{q} by {key:?} at {step}");
                }
            }
        }
    }

    /// xorshift64*
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n
        }

        fn of<'a>(&mut self, all: &[&'a str]) -> &'a str {
            all[self.below(all.len())]
        }
    }

    /// Any search there could be, whether it makes sense or not.
    fn random_search(r: &mut Rng, depth: usize) -> String {
        const TEXTS: &[&str] = &[
            "a", "b", "foo", "bar", "txt", ".txt", "*.txt", "a*", "*a*", "?oo", "f?o*", "foo bar", "uber", "\u{fc}ber", "\u{dc}BER", "stra\u{df}e", "strasse", "\u{65e5}", "2019", "(2019)", "img_", "IMG",
            "src", r"src\", r"\src", r"src\a", "c:", r"c:\", r"c:\src", r"c:\src\", r"c:\*\a*", r"c:\**.txt", r"**\a", r"s*c\*.txt", r"d:\", r"photos\", r"e:\photos\2020\a", r"windows\system32", "path:a",
            r"path:src\a", "a/b", "/src/", ".", "..", "", "\"a b\"", "\"", "*", "**", "?", "\u{1F600}", "k", "i", "e",
        ];
        const MODIFIERS: &[&str] = &["case:", "nocase:", "path:", "nopath:", "ww:", "prefix:", "suffix:", "stem:", "name:", "parentname:", "location:", "wfn:", "diacritics:", "regex:", "file:", "folder:", "startwith:", "endwith:"];
        const FUNCTIONS: &[&str] = &[
            "ext:txt", "ext:", "ext:gz;jpg", "ext:t?t", "ext:tar.gz", "size:>1kb", "size:0", "size:<5kb", "size:1kb..3kb", "size:!=0", "size:>4gb", "dm:<1971", "dm:>=1970", "dm:1970", "dc:1970-1-1", "attrib:d",
            "attrib:!d", "len:5", "len:>6", "len:<3", "path:len:>12", "depth:2", "depth:>2", "empty:", "root:", "child:a.txt", "child:*.txt", "child:ext:jpg", "childcount:>2", "childcount:0", "childfilecount:1",
            "childfoldercount:>0", r"parent:c:\src", "parent:c:", "dupe:", "sizedupe:", "audio:", "pic:", "doc:a", "video:", "exe:", "zip:", "name:a", "stem:foo", "stem:*o", "stem:a", "parentname:src", "parentname:a*",
            "ancestorname:src", "ancestorname:photos", r"location:c:\src", "location:a", r"ancestor:c:\src", r"ancestor:e:\", "dupe:name;size", "dupe:ext;size", "dupe:dm", "unique:", "unique:size;ext", "nothing:a",
        ];
        const REGEXES: &[&str] = &["^a", "a$", "^[a-c]", r"\.txt$", "a|b", "^.{3}$", r"\d+", "[^.]*$", r"\Afoo", r"txt\z", "(?i)FOO", ".", "["];
        let mut out = String::new();
        for i in 0..1 + r.below(3) {
            if i > 0 {
                out.push_str(r.of(&[" ", " ", "|", " | ", "  "]));
            }
            match r.below(if depth < 2 { 12 } else { 10 }) {
                0..=3 => out.push_str(r.of(TEXTS)),
                4 | 5 => out.push_str(r.of(FUNCTIONS)),
                6 => out.push_str(&format!("regex:{}", r.of(REGEXES))),
                7 => out.push_str(&format!("{}{}", r.of(MODIFIERS), r.of(TEXTS))),
                8 => out.push_str(&format!("{}{}{}", r.of(MODIFIERS), r.of(MODIFIERS), r.of(TEXTS))),
                9 => out.push_str(&format!("!{}", if r.below(2) == 0 { r.of(TEXTS) } else { r.of(FUNCTIONS) })),
                _ => {
                    let before = r.of(&["", "!", "case:", "file:"]);
                    out.push_str(&format!("{before}<{}>", random_search(r, depth + 1)));
                }
            }
        }
        out
    }

    /// Random searches of random trees: at once, entry by entry, and with the index laid out anew, the same is found, and
    /// nothing panics. (Others, and more: `SEARCHFORM_FUZZ=<seed>,<number of trees>`.)
    #[test]
    fn random_searches() {
        const NAMES: &[&str] = &[
            "a", "A", "ab", "a b", "a.txt", "A.TXT", "b.txt", "foo", "Foo.rs", "foo bar.md", "bar", "foo_bar", "foobar", ".git", ".gitignore", "x.tar.gz", "IMG_0001.JPG", "img_2.jpg", "\u{fc}ber.txt", "uber.txt",
            "Stra\u{df}e", "e\u{301}.txt", "\u{65e5}\u{672c}.doc", "\u{1F600}.png", "(2019) x.mkv", "2019.mkv", "a-b.c", "a..b", "no ext", "s.p.a.c.e", "Windows", "system32", "src", "SRC", "node_modules", "i\u{307}.txt",
            "\u{130}x", "K.txt", "\u{212a}.txt", "1", "01.txt",
        ];
        let asked = std::env::var("SEARCHFORM_FUZZ").unwrap_or_default();
        let (seed, trees) = asked.split_once(',').map_or((1, 48), |(seed, n)| (seed.trim().parse().unwrap(), n.trim().parse().unwrap()));
        let found = std::sync::atomic::AtomicUsize::new(0);
        (0..trees).into_par_iter().for_each(|tree: u64| {
            let mut r = Rng((seed * 1_000_003 + tree + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let mut x = Index::new();
            let mut dirs: Vec<u32> = ["C:", r"E:\Photos\2020", "D:"].iter().map(|root| x.add_root(root, meta_dir())).collect();
            for _ in 0..60 + r.below(400) {
                let dir = dirs[r.below(dirs.len())];
                match r.below(20) {
                    0..=16 => {
                        let name = if r.below(4) == 0 { format!("{}{}", r.below(30), r.of(NAMES)) } else { r.of(NAMES).to_string() };
                        if x.find_child(dir, name.as_bytes()).is_none() {
                            let (size, date) = (if r.below(40) == 0 { 5 << 30 } else { r.below(6) as u64 * 1000 }, r.below(500) as u64);
                            let folder = r.below(4) == 0;
                            let e = x.push(dir, name.as_bytes(), if folder { meta_dir() } else { meta_file(size, date) });
                            dirs.extend(folder.then_some(e));
                        }
                    }
                    17 if x.parent[dir as usize] != NONE => {
                        x.kill(dir);
                        dirs.retain(|&d| x.is_alive(d));
                    }
                    18 => {
                        let e = r.below(x.len()) as u32;
                        if x.is_alive(e) && !x.is_dir(e) {
                            x.set_meta(e, meta_file(r.below(9) as u64 * 1000, 1 + r.below(900) as u64));
                        }
                    }
                    _ if r.below(6) == 0 => {
                        x.compact();
                        dirs = x.alive.iter().map(|e| e as u32).filter(|&e| x.is_dir(e)).collect();
                    }
                    _ => {}
                }
            }
            let laid_out = x.compacted();
            for _ in 0..60 {
                let q = random_search(&mut r, 0);
                let what = || format!("{q:?} (seed {seed}, tree {tree})");
                let mods = Mods { case: r.below(9) == 0, whole_word: r.below(9) == 0, path: r.below(9) == 0, diacritics: r.below(9) == 0, ..Mods::default() };
                let Ok(node) = parse(&q, mods) else { continue };
                let (hits, again) = match (run(&x, &node), run(&laid_out, &node)) {
                    (Ok(a), Ok(b)) => (a, b),
                    (Err(a), Err(b)) if a == b => continue, // (a regex that isn't one)
                    (a, b) => panic!("{}: {:?} or {:?}", what(), a.err(), b.err()),
                };
                if !q.contains("dupe") && !q.contains("unique") {
                    let c = compile(&x, &node).unwrap();
                    let mut slow = par_bits(x.len(), |e| one(&x, &c, e, &mut Vec::new()));
                    slow.and(&x.alive);
                    assert!(hits == slow, "{}: at once and one by one", what());
                }
                let key = SortKey::ALL[r.below(7)];
                let list = |x: &Index, hits: &Bits| {
                    let mut v: Vec<(String, String)> = sort::ordered(x, hits, key, false).iter().map(|e| (key_of(x, key, e), x.path(e))).collect();
                    let keys: Vec<String> = v.iter().map(|x| x.0.clone()).collect();
                    v.sort();
                    (keys, v)
                };
                assert_eq!(list(&x, &hits), list(&laid_out, &again), "{}, by {key:?}: laid out anew", what());
                found.fetch_add(hits.count(), std::sync::atomic::Ordering::Relaxed);
            }
        });
        assert!(found.into_inner() > trees as usize * 1000, "searches that find something");
    }

    fn wtf8(x: &Index, e: u32) -> String {
        crate::index::wtf8_lossy(x.name(e))
    }

    fn key_of(x: &Index, key: SortKey, e: u32) -> String {
        match key {
            SortKey::Name => wtf8(x, e),
            SortKey::Path => x.path(e),
            SortKey::Size => x.size(e).to_string(),
            SortKey::Ext => format!("{:?} {}", if x.is_dir(e) { &b""[..] } else { sort::ext_of(x.name(e)) }, wtf8(x, e)),
            SortKey::Mtime => x.mtime[e as usize].to_string(),
            SortKey::Ctime => x.ctime[e as usize].to_string(),
            SortKey::Attr => x.attr(e).to_string(),
        }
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
    fn names_of_folders_above() {
        let mut x = crate::index::Index::new();
        let c = x.add_root("C:", meta_dir());
        let work = x.push(c, b"Work", meta_dir());
        let old = x.push(work, b"Old work", meta_dir());
        x.push(work, b"plan.txt", meta_file(1, 1));
        x.push(old, b"plan.old.txt", meta_file(1, 1));
        x.push(old, b"work.txt", meta_file(1, 1));
        let nas = x.add_root(r"\\nas\media\Films", meta_dir());
        x.push(nas, b"Heat.mkv", meta_file(1, 1));
        let (plan, oldest, own, folder) = (r"C:\Work\plan.txt", r"C:\Work\Old work\plan.old.txt", r"C:\Work\Old work\work.txt", r"C:\Work\Old work");
        assert_eq!(find(&x, "parentname:work"), [folder, oldest, own, plan]);
        assert_eq!(find(&x, "wfn:parentname:work"), [folder, plan]);
        assert_eq!(find(&x, "parentname:*work file:"), [oldest, own, plan]);
        assert_eq!(find(&x, "case:parentname:work"), [oldest, own]);
        assert_eq!(find(&x, "ancestorname:old"), [oldest, own]);
        assert_eq!(find(&x, "wfn:ancestorname:work"), [folder, oldest, own, plan]);
        assert_eq!(find(&x, r"location:c:\work"), [folder, oldest, own, plan]);
        assert_eq!(find(&x, r"location:work\old"), [oldest, own]);
        assert_eq!(find(&x, r"wfn:location:c:\work"), [folder, plan]);
        assert_eq!(find(&x, r"ancestor:c:\work\"), [folder, oldest, own, plan]);
        assert_eq!(find(&x, r"ancestor:c:\work\old"), Vec::<String>::new(), "a whole folder");
        // The folders a root is in, which have no entries.
        let films = [r"\\nas\media\Films", r"\\nas\media\Films\Heat.mkv"];
        for q in ["ancestorname:media", r"ancestor:\\NAS\media", r"ancestor:\\nas", r"loc:nas\media"] {
            assert_eq!(find(&x, q), films, "{q}");
        }
        assert_eq!(find(&x, "parentname:media"), [films[0]]);
        assert_eq!(find(&x, "wfn:parentname:films"), [films[1]]);
        assert_eq!(find(&x, "wfn:ancestorname:films"), [films[1]]);
        assert_eq!(find(&x, r"ancestor:\\nas\med"), Vec::<String>::new());
        // Names alone, also those that look like a path, and with Match path on.
        assert_eq!(find(&x, "path:name:work"), [r"C:\Work", folder, own]);
        assert_eq!(find(&x, r"name:c:\"), Vec::<String>::new());
        assert_eq!(find(&x, "stem:plan.old"), [oldest]);
        assert_eq!(find(&x, "stem:txt"), Vec::<String>::new());
        assert_eq!(find(&x, "wfn:stem:work"), [r"C:\Work", own], "a folder has no extension");
        assert_eq!(find(&x, "endwith:n stem:*n"), Vec::<String>::new());
        assert_eq!(find(&x, "stem:*n"), [plan]);
    }

    #[test]
    fn words_and_lengths() {
        let mut x = crate::index::Index::new();
        let r = x.add_root("C:", meta_dir());
        for n in ["catalog.txt", "bobcat.txt", "cat.txt", "\u{1F600}.md", "\u{e9}\u{65e5}.md"] {
            x.push(r, n.as_bytes(), meta_file(1, 1));
        }
        assert_eq!(find(&x, "prefix:cat"), [r"C:\cat.txt", r"C:\catalog.txt"]);
        assert_eq!(find(&x, "suffix:cat"), [r"C:\bobcat.txt", r"C:\cat.txt"]);
        assert_eq!(find(&x, "prefix:suffix:cat"), find(&x, "ww:cat"));
        assert_eq!(find(&x, "prefix:\u{e9}"), ["C:\\\u{e9}\u{65e5}.md"]);
        assert_eq!(find(&x, "len:5"), ["C:\\\u{e9}\u{65e5}.md", "C:\\\u{1F600}.md"], "an emoji is two, as Windows counts");
        assert_eq!(find(&x, "path:len:8"), find(&x, "len:5"));
    }

    #[test]
    fn duplicates_by_several_properties() {
        let mut x = crate::index::Index::new();
        let r = x.add_root("C:", meta_dir());
        let (a, b, c) = (x.push(r, b"a", meta_dir()), x.push(r, b"b", meta_dir()), x.push(r, b"c", meta_dir()));
        for (dir, name, size, date) in [(a, "x.txt", 5, 1), (b, "X.TXT", 5, 2), (c, "x.txt", 6, 1), (a, "y.txt", 5, 1), (b, "z.md", 5, 1), (c, "only.md", 7, 9)] {
            x.push(dir, name.as_bytes(), meta_file(size, date));
        }
        let names = |q: &str| find(&x, &format!("{q} file:")).iter().map(|p| p[3..].to_string()).collect::<Vec<_>>();
        assert_eq!(names("dupe:"), [r"a\x.txt", r"b\X.TXT", r"c\x.txt"]);
        assert_eq!(names("dupe:name;size"), [r"a\x.txt", r"b\X.TXT"]);
        assert_eq!(names("dupe:name;dm"), [r"a\x.txt", r"c\x.txt"]);
        assert_eq!(names("dupe:name;size;dm"), Vec::<String>::new());
        assert_eq!(names("dupe:size;ext"), [r"a\x.txt", r"a\y.txt", r"b\X.TXT"]);
        assert_eq!(names("dupe:ext;dm;size"), [r"a\x.txt", r"a\y.txt"]);
        assert_eq!(names("unique:"), [r"a\y.txt", r"b\z.md", r"c\only.md"]);
        assert_eq!(names("unique:size"), [r"c\only.md", r"c\x.txt"]);
        assert_eq!(names("unique: ext:md size:5"), [r"b\z.md"]);
        assert_eq!(names("!unique:"), names("dupe:"), "among everything there is, inside a NOT");
    }

    #[test]
    fn duplicates() {
        let mut x = sample();
        let users = x.lookup(r"C:\Users").unwrap();
        x.push(users, b"WIN.INI", meta_file(10, 4));
        x.push(users, b"other.bin", meta_file(1000, 4));
        assert_eq!(find(&x, "dupe:"), vec![r"C:\Users\WIN.INI", r"C:\Windows\win.ini"]);
        assert_eq!(find(&x, "dupe: users"), Vec::<String>::new(), "a duplicate needs a twin among the results");
        let files = vec![r"C:\Users\WIN.INI", r"C:\Users\a.TXT", r"C:\Users\other.bin", r"C:\Windows\win.ini"];
        assert_eq!(find(&x, "sizedupe: file:"), files);
        assert_eq!(find(&x, "sizedupe: folder:"), vec!["D:", r"D:\Music"], "folders by their total size");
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
        // `*` stays within one name of the path, `**` doesn't; the text starts where a name does.
        let below = find(&x, r"c:\windows\");
        assert_eq!(find(&x, r"c:\*.exe"), Vec::<String>::new());
        assert_eq!(find(&x, r"c:\**.exe"), vec![r"C:\Windows\System32\notepad.exe"]);
        assert_eq!(find(&x, r"c:\**\note*"), vec![r"C:\Windows\System32\notepad.exe"]);
        assert_eq!(find(&x, r"c:\*\win*"), vec![r"C:\Windows\win.ini"]);
        for q in [r"windows\*", r"W?ndows\*", r"\windows\*", r"*\windows\*", r"c:\windows\*", "windows/*"] {
            assert_eq!(find(&x, q), vec![r"C:\Windows\System32", r"C:\Windows\win.ini"], "{q}");
        }
        for q in [r"windows\**", r"win*\", r"*\w*s\", r"startwith:c:\win*\", r"w**s\"] {
            assert_eq!(find(&x, q), below, "{q}");
        }
        assert_eq!(find(&x, r"ows\*"), Vec::<String>::new());
        assert_eq!(find(&x, "path:win*"), vec![r"C:\Windows", r"C:\Windows\win.ini"]);
        assert_eq!(find(&x, "path:*win*").len(), 4, "anywhere in the path");
        assert_eq!(find(&x, r"startwith:c:\win*"), find(&x, r"startwith:c:\win"));
        // A drive is a path as well.
        assert_eq!(find(&x, "c:").len(), 7);
        assert_eq!(find(&x, "d: s"), vec![r"D:\Music", r"D:\Music\song.mp3"]);
        assert_eq!(find(&x, r"case:c:\Users\a"), vec![r"C:\Users\a.TXT"], "a drive's letter in either case");
        assert_eq!(find(&x, r"case:c:\users\a"), Vec::<String>::new());
        assert_eq!(find(&x, "ww:path:*win*").len(), 4);
        // The longest path, not the longest name.
        assert_eq!(find(&x, "path:len:>=31"), vec![r"C:\Windows\System32\notepad.exe"]);
        assert_eq!(find(&x, "path:len:<3"), vec!["C:", "D:"]);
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
    fn letters_with_marks() {
        let mut x = crate::index::Index::new();
        let r = x.add_root("C:", meta_dir());
        let cafe = x.push(r, "Caf\u{e9}".as_bytes(), meta_dir());
        for n in ["\u{dc}ber.txt", "uber.txt", "Stra\u{df}e.txt", "e\u{301}.txt", "\u{43f}\u{440}\u{438}\u{432}\u{435}\u{442}.txt"] {
            x.push(cafe, n.as_bytes(), meta_file(1, 1));
        }
        let names = |q: &str| -> Vec<String> { find(&x, q).iter().map(|p| p.rsplit('\\').next().unwrap().to_string()).collect() };
        let both = ["uber.txt", "\u{dc}ber.txt"];
        for q in ["uber", "\u{fc}BER", "wfn:uber.txt", "ww:uber", "u?er.txt", "startwith:ub", "case:\u{fc}ber|case:Uber", r"cafe\uber", r"caf?\*ber.txt", "caf\u{e9}\\ **ber.txt"] {
            assert_eq!(names(q), both, "{q}");
        }
        assert_eq!(names("diacritics:uber"), ["uber.txt"]);
        assert_eq!(names("diacritics:\u{dc}ber"), ["\u{dc}ber.txt"]);
        assert_eq!(names("regex:^uber"), ["uber.txt"]);
        assert_eq!(names("strasse"), ["Stra\u{df}e.txt"]);
        assert_eq!(names("?.txt"), ["e\u{301}.txt"], "a letter with its mark is one");
        assert_eq!(names("??.txt"), Vec::<String>::new());
        assert_eq!(names("\u{41f}\u{420}\u{418}"), ["\u{43f}\u{440}\u{438}\u{432}\u{435}\u{442}.txt"], "any script, in either case");
    }

    #[test]
    fn extensions_folders_and_counts() {
        let mut x = sample();
        let users = x.lookup(r"C:\Users").unwrap();
        for n in ["a.tar.gz", "b.gz", ".hidden", "README", "x.docx"] {
            x.push(users, n.as_bytes(), meta_file(1, 1));
        }
        let names = |q: &str| -> Vec<String> { find(&x, q).iter().map(|p| p.rsplit('\\').next().unwrap().to_string()).collect() };
        assert_eq!(names("ext:gz"), ["a.tar.gz", "b.gz"]);
        assert_eq!(names("ext:tar.gz"), ["a.tar.gz"]);
        assert_eq!(names("ext:.HIDDEN"), [".hidden"]);
        assert_eq!(names("ext:"), ["README"]);
        assert_eq!(names("ext:do?x;g*"), ["a.tar.gz", "b.gz", "x.docx"]);
        // Folders by what is directly in them.
        assert_eq!(names("child:win.ini"), ["Windows"]);
        assert_eq!(names("child:ini"), Vec::<String>::new(), "the whole name");
        assert_eq!(names("child:*.ini|child:ext:mp3"), ["Windows", "Music"]);
        assert_eq!(names("childcount:2"), ["C:", "Windows"]);
        assert_eq!(names("childfilecount:>1"), ["Users"]);
        assert_eq!(names("childfoldercount:1"), ["Windows", "D:"]);
        assert_eq!(names("childcount:0"), Vec::<String>::new());
        // A folder and a file of the same name aren't duplicates.
        x.push(users, b"windows", meta_file(1, 1));
        assert_eq!(find(&x, "dupe:"), Vec::<String>::new());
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
        assert_eq!(find(&x, r"photos\*"), vec![r"E:\Photos\2020"]);
        assert_eq!(find(&x, r"photos\*\*"), vec![r"E:\Photos\2020\a.jpg"]);
        assert_eq!(find(&x, r"ph*\"), all);
        assert_eq!(find(&x, r"m*a\m*\*"), vec![r"\\nas\media\Movies\Heat.mkv"]);
        assert_eq!(find(&x, "depth:3"), vec![r"E:\Photos\2020\a.jpg", r"\\nas\media\Movies\Heat.mkv"], "from the drive");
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
        let cafe = x.push(users, "Caf\u{e9}".as_bytes(), meta_dir());
        x.push(cafe, "d\u{e9}j\u{e0}.lnk".as_bytes(), meta_file(1, 1));
        for q in [
            r"c:\users\ *.lnk", r"*.lnk c:\users\", r"*.lnk !docs\", "file1 ext:lnk", "ext:lnk size:<100 users\\", r"*.lnk users\*\*", r"*.lnk u*s\", r"*.lnk c:\**s\*",
            r"*.lnk cafe\*", r"*.lnk cafe\deja", r"*.lnk path:ww:docs", r"*.lnk ww:users\docs", "*.lnk c:", r"*.lnk \docs\f*",
        ] {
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
