//! What every search of `tests/searches.txt` has to find among the test files (`examples/shared/files.rs`): the answers of
//! 0.1.0.4, which `examples/compare.rs` had held against Everything's own. A search whose answer is meant to change, and a
//! new one (a line with nothing but the search), get theirs written by
//!
//!   $env:SEARCHFORM_ANSWERS = "write"; cargo test --lib answers; Remove-Item Env:SEARCHFORM_ANSWERS
//!
//! and git shows what has changed.

use std::collections::{BTreeSet, HashMap};

use rayon::prelude::*;

use super::values::{Clock, utc_midnight};
use super::{AUDIO, DOC, EXE, Mods, PIC, VIDEO, ZIP, eval, parse_at};
use crate::index::{ATTR_DIR, Index, Meta};

#[path = "../../examples/shared/files.rs"]
mod files;

use files::{File, When};

/// Where the test files are, and one beside it with the same files: searches are for what is in the first.
const FOLDER: &str = r"C:\Users\Public\Documents\Tests\Search\cmp";
const BESIDE: &str = r"C:\Users\Public\Documents\Tests\Search\cmp2";

/// Wednesday 2026-12-16, 15:00 UTC; weeks start on Sunday, dates are written month/day/year.
fn clock() -> Clock {
    Clock { today: (2026, 12, 16), now: utc_midnight(2026, 12, 16) + 15 * 36_000_000_000, first_day_of_week: 6, date_order: 0, midnight: utc_midnight }
}

fn index(files: &[File]) -> Index {
    let now = clock().now;
    let dir = Meta { size: 0, mtime: now, ctime: now, attr: ATTR_DIR };
    let mut x = Index::new();
    x.add_root("D:", dir);
    let drive = x.add_root("C:", dir);
    for folder in [BESIDE, FOLDER] {
        let above = |x: &mut Index, top: u32, name: &str| x.find_child(top, name.as_bytes()).unwrap_or_else(|| x.push(top, name.as_bytes(), dir));
        let top = folder.split('\\').skip(1).fold(drive, |top, name| above(&mut x, top, name));
        for f in files {
            let (parent, name) = f.path.rsplit_once('\\').map_or((top, &f.path[..]), |(p, n)| (x.lookup(&format!(r"{folder}\{p}")).unwrap(), n));
            let when = match f.when {
                When::Now(secs) => now.saturating_add_signed(secs * 10_000_000),
                When::At(secs) => utc_midnight(1970, 1, 1) + secs * 10_000_000,
            };
            x.push(parent, name.as_bytes(), if f.dir { dir } else { Meta { size: f.size as u64, mtime: when, ctime: now, attr: f.attr.unwrap_or(0x20) } });
        }
    }
    x
}

/// Places in the list of files as the table has them: `1-7,9`.
fn write(places: &BTreeSet<usize>) -> String {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for &p in places {
        match runs.last_mut() {
            Some(r) if r.1 + 1 == p => r.1 = p,
            _ => runs.push((p, p)),
        }
    }
    runs.iter().map(|&(a, b)| if a == b { a.to_string() } else { format!("{a}-{b}") }).collect::<Vec<_>>().join(",")
}

fn read(s: &str) -> BTreeSet<usize> {
    let number = |s: &str| s.parse::<usize>().unwrap();
    s.split(',').filter(|r| !r.is_empty()).flat_map(|r| r.split_once('-').map_or_else(|| number(r)..=number(r), |(a, b)| number(a)..=number(b))).collect()
}

/// What a search finds, or why it can't be read.
type Answer = Result<BTreeSet<usize>, String>;

#[test]
fn every_search_has_its_answer() {
    let files = files::files(&[AUDIO, ZIP, DOC, EXE, PIC, VIDEO]);
    let built = index(&files);
    let laid_out = built.compacted();
    // Everything there is, by its place in the table: the test files, then the others.
    let mut paths: Vec<String> = (0..built.len() as u32).map(|e| built.path(e)).collect();
    paths.sort_by_cached_key(|p| (p.strip_prefix(FOLDER).is_none_or(|p| !p.starts_with('\\')), p.clone()));
    assert!(paths.iter().zip(&files).all(|(p, f)| p[FOLDER.len() + 1..] == f.path));
    let place: HashMap<&str, usize> = paths.iter().enumerate().map(|(i, p)| (p.as_str(), i)).collect();
    let toggles = [
        Mods::default(),
        Mods { case: true, ..Mods::default() },
        Mods { whole_word: true, ..Mods::default() },
        Mods { path: true, ..Mods::default() },
        Mods { diacritics: true, ..Mods::default() },
    ];
    let answer = |search: &str, mods: Mods| -> Answer {
        let search = format!(r"{FOLDER}\ {}", search.replace("{folder}", FOLDER).replace("{name}", "cmp"));
        let find = |x: &Index| -> Answer {
            Ok(eval::run(x, &parse_at(&search, mods, &clock)?)?.iter().map(|e| place[&x.path(e as u32)[..]]).collect())
        };
        let found = find(&built);
        assert_eq!(found, find(&laid_out), "{search} {mods:?}, once the index is laid out anew");
        found
    };
    let shown = |r: &Answer| r.as_ref().map_or_else(|e| format!("({e})"), write);
    let lines: Vec<&str> = files::lines().collect();
    if std::env::var("SEARCHFORM_ANSWERS").is_ok_and(|v| v == "write") {
        let line = |l: &str| {
            if l.starts_with("//") {
                return l.to_string();
            }
            let search = l.split('\t').next().unwrap();
            let found: Vec<String> = toggles.iter().map(|&m| shown(&answer(search, m))).collect();
            let rest = found[1..].iter().map(|f| if *f == found[0] { "=" } else { f });
            [search, &found[0]].into_iter().chain(rest).collect::<Vec<_>>().join("\t")
        };
        let table: Vec<String> = files::TABLE.lines().collect::<Vec<_>>().into_par_iter().map(line).collect();
        return std::fs::write(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/searches.txt"), table.join("\n") + "\n").unwrap();
    }
    let wrong = |l: &&str| -> Vec<String> {
        let mut columns = l.split('\t');
        let search = columns.next().unwrap();
        let want: Vec<&str> = columns.collect();
        assert_eq!(want.len(), toggles.len(), "{search:?}: the table doesn't have its answers yet (how they get there is above)");
        let check = |(i, &mods): (usize, &Mods)| {
            let want = if want[i] == "=" { want[0] } else { want[i] };
            let got = answer(search, mods);
            if shown(&got) == want {
                return None;
            }
            let names = |of: BTreeSet<usize>| of.iter().take(8).map(|&p| paths[p].strip_prefix(FOLDER).unwrap_or(&paths[p])).collect::<Vec<_>>().join(" | ");
            Some(match &got {
                Ok(got) if !want.starts_with('(') => {
                    let want = read(want);
                    format!("{search:?} {mods:?}: missing [{}], too many [{}]", names(&want - got), names(got - &want))
                }
                _ => format!("{search:?} {mods:?}: {} instead of {want}", shown(&got)),
            })
        };
        toggles.iter().enumerate().filter_map(check).collect()
    };
    let wrong: Vec<String> = lines.par_iter().flat_map_iter(wrong).collect();
    assert!(lines.len() > 300 && wrong.is_empty(), "{} answers are wrong:\n{}", wrong.len(), wrong.join("\n"));
}
