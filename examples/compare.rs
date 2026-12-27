//! The search syntax against Everything's own: a folder of test files is searched by a running Everything (through its
//! IPC) and by SearchForm's engine, and every search whose results differ is shown.
//!
//!   cargo run --release --example compare -- <folder> [--show] [--flags=N] ["search" ...]
//!
//! With `--show`, both results of each search are listed whole, to learn how Everything reads it. `--flags` switches the
//! window's toggles on for all of them: 1 match case, 2 whole words, 4 path, 16 diacritics (added up). `--answers`
//! only lists what SearchForm finds, without Everything: the same from two versions can be compared.
//!
//! The folder (its name must start with `cmp`) is emptied and filled first; it must be on a drive Everything indexes.
//!
//! These differ on purpose: an empty alternative (`jpg|`) is every file in Everything and nothing here, as it is while
//! the second one is being typed; a stray `>` is ignored; `dupe:` names that differ in an accent aren't the same; the
//! kinds of files (`video:`...) have a few more here.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use searchform::engine::{Engine, Options, Query};
use searchform::index::sort::SortKey;
use searchform::search::{AUDIO, DOC, EXE, Mods, PIC, VIDEO, ZIP};

#[path = "shared/everything.rs"]
mod everything;
#[path = "shared/files.rs"]
mod files;

use files::When;

fn set_attributes(p: &Path, a: u32) {
    let w: Vec<u16> = p.to_string_lossy().encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated path.
    unsafe { windows_sys::Win32::Storage::FileSystem::SetFileAttributesW(w.as_ptr(), a) };
}

/// Makes the test files.
fn fill(folder: &Path) {
    let now = SystemTime::now();
    let all = files::files(&[AUDIO, ZIP, DOC, EXE, PIC, VIDEO]);
    all.iter().filter(|f| f.dir).for_each(|f| std::fs::create_dir_all(folder.join(&f.path)).unwrap());
    for f in all.iter().filter(|f| !f.dir) {
        let p = folder.join(&f.path);
        std::fs::write(&p, vec![b'z'; f.size]).unwrap();
        let when = match f.when {
            When::Now(secs) if secs < 0 => now - Duration::from_secs(secs.unsigned_abs()),
            When::Now(secs) => now + Duration::from_secs(secs as u64),
            When::At(secs) => SystemTime::UNIX_EPOCH + Duration::from_secs(secs),
        };
        std::fs::File::options().write(true).open(&p).unwrap().set_times(std::fs::FileTimes::new().set_modified(when)).unwrap();
        if let Some(a) = f.attr {
            set_attributes(&p, a);
        }
    }
}

/// Removes what [`fill`] made (read-only files first lose that).
fn clear(folder: &Path) {
    for f in walk(folder) {
        set_attributes(&f, 0x80);
    }
    let _ = std::fs::remove_dir_all(folder);
}

fn walk(d: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(d).into_iter().flatten().flatten().flat_map(|e| if e.path().is_dir() { walk(&e.path()) } else { vec![e.path()] }).collect()
}

/// Files and folders below `d`.
fn count(d: &Path) -> usize {
    std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| 1 + count(&e.path())).sum()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let folder = PathBuf::from(args.first().expect("a folder"));
    assert!(folder.file_name().is_some_and(|n| n.to_string_lossy().starts_with("cmp")), "the folder's name must start with cmp: it is emptied");
    let show = args.iter().any(|a| a == "--show");
    let flags: u32 = args.iter().find_map(|a| a.strip_prefix("--flags=")).map_or(0, |n| n.parse().expect("a number"));
    let mods = Mods { case: flags & 1 != 0, whole_word: flags & 2 != 0, path: flags & 4 != 0, diacritics: flags & 16 != 0, ..Mods::default() };
    let given: Vec<String> = args[1..].iter().filter(|a| !a.starts_with("--")).cloned().collect();
    let searches: Vec<String> = if given.is_empty() { files::lines().map(|l| l.split('\t').next().unwrap().to_string()).collect() } else { given };
    clear(&folder);
    fill(&folder);
    let path = folder.to_string_lossy().into_owned();
    // SAFETY: before any other thread exists. (The engine's log then goes beside the test's index.)
    unsafe { std::env::set_var("SEARCHFORM_DATA", folder.parent().unwrap()) };
    let opts = Options { skip: ('A'..='Z').map(|c| format!("{c}:")).collect(), folders: vec![path.clone()], ..Default::default() };
    let db = folder.with_extension("db");
    let eng = Engine::start(opts, db.clone(), Box::new(|| {}));
    let ours = |text: &str| -> Result<BTreeSet<String>, String> {
        let r = eng.search(&Query { text: text.to_string(), filter: String::new(), mods, sort: SortKey::Name, desc: false, refresh: false });
        if let Some(e) = r.error {
            return Err(e);
        }
        let idx = eng.index.read().unwrap();
        Ok(r.ids.iter().map(|e| idx.path(e)).collect())
    };
    let name = |p: &String| p[path.len()..].trim_start_matches('\\').to_string();
    let query = |q: &str| format!("{path}\\ {}", q.replace("{folder}", &path).replace("{name}", path.rsplit('\\').next().unwrap()));
    if args.iter().any(|a| a == "--answers") {
        let (made, t) = (count(&folder), Instant::now());
        while t.elapsed() < Duration::from_secs(60) && ours(&query("")).map_or(0, |s| s.len()) != made {
            std::thread::sleep(Duration::from_millis(200));
        }
        eng.index.write().unwrap().compact(); // (a small index isn't by itself)
        for q in &searches {
            println!("{q:?}: {}", ours(&query(q)).map_or_else(|e| e, |s| s.iter().map(&name).collect::<Vec<_>>().join(" | ")));
        }
        eng.shutdown();
        clear(&folder);
        let _ = std::fs::remove_file(&db);
        return;
    }
    let client = everything::Client::new();
    let ev = everything::everything().expect("Everything must be running");
    let theirs = |text: &str| client.query(ev, text, flags, u32::MAX, everything::REQUEST_FULL_PATH, everything::SORT_NAME).map(|r| everything::full_paths(&r).into_iter().collect::<BTreeSet<_>>());
    // Everything in the folder, which both have to have first.
    let all = query("");
    let made = count(&folder);
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(60) && (theirs(&all).map_or(0, |s| s.len()) != made || ours(&all).map_or(0, |s| s.len()) != made) {
        std::thread::sleep(Duration::from_millis(200));
    }
    println!("{} files and folders, in both after {:.1?}: {}", ours(&all).map_or(0, |s| s.len()), t.elapsed(), ours(&all).ok() == theirs(&all));
    let some = |s: Vec<&String>| format!("{}{}", s.iter().take(6).map(|p| format!("{:?}", name(p))).collect::<Vec<_>>().join(", "), if s.len() > 6 { format!(" and {} more", s.len() - 6) } else { String::new() });
    let mut different = 0;
    for q in &searches {
        let text = query(q);
        let (Some(e), s) = (theirs(&text), ours(&text)) else {
            println!("{q:?}: Everything didn't answer");
            continue;
        };
        let (s, error) = match s {
            Ok(s) => (s, None),
            Err(e) => (BTreeSet::new(), Some(e)),
        };
        if show {
            let list = |v: &BTreeSet<String>| v.iter().take(60).map(&name).collect::<Vec<_>>().join(" | ");
            println!("{q:?}\n   Everything {:>4}: {}\n   SearchForm {:>4}: {}", e.len(), list(&e), s.len(), error.as_deref().map_or_else(|| list(&s), str::to_string));
        }
        if e != s {
            different += 1;
            if show {
                continue;
            }
            println!("{q:?}: Everything {}, SearchForm {}{}", e.len(), s.len(), error.map_or(String::new(), |m| format!(" ({m})")));
            if !e.is_subset(&s) {
                println!("      only Everything: {}", some(e.difference(&s).collect()));
            }
            if !s.is_subset(&e) {
                println!("      only SearchForm: {}", some(s.difference(&e).collect()));
            }
        }
    }
    println!("{different} of {} searches differ", searches.len());
    eng.shutdown();
    clear(&folder);
    let _ = std::fs::remove_file(&db);
}
