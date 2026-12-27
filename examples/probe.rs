//! Measures the engine on this PC's real folders.
//!
//!   cargo run --release --example probe -- walk D:\Data [threads]
//!   cargo run --release --example probe -- search C:\ "query" "query" ...
//!   cargo run --release --example probe -- measure index.db copy.db "query" "query@size" ...

use std::sync::atomic::{AtomicBool, AtomicU64};
use std::time::Instant;

use searchform::fs::scan;
use searchform::index::{ATTR_DIR, Bits, Index, Meta, sort};
use searchform::search::{Mods, eval, parse};

fn build(root: &str, threads: usize) -> Index {
    let t = Instant::now();
    let tree = scan::walk(root.trim_end_matches('\\').as_bytes(), threads, &AtomicBool::new(false), &AtomicU64::new(0), &|_| false);
    let walked = t.elapsed();
    let mut idx = Index::new();
    let r = idx.add_root(root.trim_end_matches('\\'), Meta { attr: ATTR_DIR, ..Default::default() });
    let t2 = Instant::now();
    scan::add_tree(&mut idx, r, &tree);
    let added = t2.elapsed();
    drop(tree);
    let t3 = Instant::now();
    let built = sort::build(&idx, &sort::PRESORTED);
    idx.sorts.install(built);
    eprintln!(
        "{root}: {} entries ({} failed folders) walk {:.2?} with {threads} threads, index {:.2?}, orders {:.2?}, names {} MB",
        idx.len(),
        0,
        walked,
        added,
        t3.elapsed(),
        (idx.names.uniq.bytes.len() + idx.names.tail.bytes.len()) >> 20
    );
    idx
}

fn private_mb() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c: PROCESS_MEMORY_COUNTERS_EX = unsafe { std::mem::zeroed() };
    c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    unsafe { GetProcessMemoryInfo(GetCurrentProcess(), (&mut c as *mut PROCESS_MEMORY_COUNTERS_EX).cast(), c.cb) };
    (c.PrivateUsage >> 20) as u64
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("walk") => {
            let threads = args.get(2).and_then(|t| t.parse().ok()).unwrap_or(16);
            build(&args[1], threads);
        }
        Some("search") => {
            let idx = build(&args[1], 32);
            for q in &args[2..] {
                let node = parse(q, Mods::default()).unwrap();
                let mut times = Vec::new();
                let mut count = 0;
                let mut sorted = 0;
                for _ in 0..7 {
                    let t = Instant::now();
                    let hits: Bits = eval::run(&idx, &node).unwrap();
                    let ids = sort::ordered(&idx, &hits, sort::SortKey::Name, false);
                    times.push(t.elapsed());
                    count = hits.count();
                    sorted = ids.len();
                }
                times.sort();
                eprintln!("{q:>24}: {count:>9} hits ({sorted} sorted)  median {:.2?}  best {:.2?}", times[3], times[0]);
            }
        }
        Some("slow") => {
            // Parallel listing with a time per folder: the slowest folders, and where time goes.
            use std::sync::Mutex;
            let root = args[1].trim_end_matches('\\').to_string();
            let queue = Mutex::new(vec![root.into_bytes()]);
            let times = Mutex::new(Vec::new());
            let busy = std::sync::atomic::AtomicUsize::new(0);
            let t0 = Instant::now();
            let nthreads: usize = args.get(2).and_then(|t| t.parse().ok()).unwrap_or(32);
            std::thread::scope(|s| {
                for _ in 0..nthreads {
                    s.spawn(|| {
                        let mut buf = Vec::new();
                        loop {
                            let job = queue.lock().unwrap().pop();
                            let Some(path) = job else {
                                if busy.load(std::sync::atomic::Ordering::SeqCst) == 0 { break; }
                                std::thread::sleep(std::time::Duration::from_millis(1));
                                continue;
                            };
                            busy.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            let t = Instant::now();
                            let l = scan::list_dir(&path, &mut buf);
                            let el = t.elapsed();
                            let mut kids = Vec::new();
                            if let Ok(l) = &l {
                                for it in &l.items {
                                    if scan::descend(it) {
                                        let mut c = path.clone();
                                        c.push(b'\\');
                                        c.extend_from_slice(l.name(it));
                                        kids.push(c);
                                    }
                                }
                            }
                            let n = l.as_ref().map(|l| l.items.len()).unwrap_or(0);
                            times.lock().unwrap().push((el, n, String::from_utf8_lossy(&path).into_owned(), l.is_err()));
                            queue.lock().unwrap().extend(kids);
                            busy.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                        }
                    });
                }
            });
            let mut t = times.into_inner().unwrap();
            let total: std::time::Duration = t.iter().map(|x| x.0).sum();
            let entries: usize = t.iter().map(|x| x.1).sum();
            let errs = t.iter().filter(|x| x.3).count();
            eprintln!("{} folders, {entries} entries, {errs} failed, wall {:.2?}, summed {:.2?}", t.len(), t0.elapsed(), total);
            t.sort_by_key(|x| std::cmp::Reverse(x.0));
            for x in t.iter().take(25) {
                eprintln!("{:>10.2?} {:>7} {}{}", x.0, x.1, x.2, if x.3 { " (failed)" } else { "" });
            }
        }
        Some("engine") => {
            // The whole engine on this PC's drives (default options), with the index saved to args[1].
            use searchform::engine::{Engine, Options, Query};
            let db = std::path::PathBuf::from(&args[1]);
            let t = Instant::now();
            let eng = Engine::start(Options::default(), db, Box::new(|| {}));
            let mut last = String::new();
            loop {
                std::thread::sleep(std::time::Duration::from_millis(500));
                let s = eng.status();
                let line = format!("{:?} {:?}", s.indexing, s.methods);
                if line != last {
                    eprintln!("{:>7.1?} {line}", t.elapsed());
                    last = line;
                }
                if s.loaded && s.indexing.is_empty() && t.elapsed().as_secs() > 3 {
                    break;
                }
            }
            eprintln!("ready after {:.1?}; {} live entries; private memory {} MB", t.elapsed(), eng.index.read().unwrap().live, private_mb());
            for text in args[2..].iter() {
                let q = Query { text: text.clone(), filter: String::new(), mods: Default::default(), sort: sort::SortKey::Name, desc: false, refresh: false };
                let mut times = Vec::new();
                let mut n = 0;
                for _ in 0..9 {
                    let r = eng.search(&q);
                    times.push(r.took);
                    n = r.ids.len();
                }
                times.sort();
                eprintln!("{text:>24}: {n:>9} results  median {:.2?}  best {:.2?}", times[4], times[0]);
            }
            let t2 = Instant::now();
            eng.shutdown();
            eprintln!("shutdown (save) {:.1?}", t2.elapsed());
        }
        Some("pooldiff") => {
            // Pool D: through the pool vs through its members, merged: what differs?
            use searchform::fs::volumes;
            let letter = args[1].trim_end_matches('\\').to_string();
            let pool = volumes::pools(&volumes::volumes()).into_iter().find(|p| p.letter.eq_ignore_ascii_case(&letter)).unwrap();
            let progress = AtomicU64::new(0);
            let cancel = AtomicBool::new(false);
            let t = Instant::now();
            let trees: Vec<scan::Tree> = pool.members.iter().map(|m| scan::walk(m.path().as_bytes(), 8, &cancel, &progress, &|_| false)).collect();
            let fails: u64 = trees.iter().map(|t| t.failed).sum();
            let merged = scan::merge(trees);
            let mut a = Index::new();
            let ra = a.add_root(&letter, Meta { attr: ATTR_DIR, ..Default::default() });
            scan::add_tree(&mut a, ra, &merged);
            eprintln!("members: {} entries, {fails} failed, {:.1?}", a.len(), t.elapsed());
            let t = Instant::now();
            let pt = scan::walk(letter.as_bytes(), 8, &cancel, &progress, &|_| false);
            let mut b = Index::new();
            let rb = b.add_root(&letter, Meta { attr: ATTR_DIR, ..Default::default() });
            scan::add_tree(&mut b, rb, &pt);
            eprintln!("pool: {} entries, {} failed, {:.1?}", b.len(), pt.failed, t.elapsed());
            let mut only_a = std::collections::BTreeMap::<String, u64>::new();
            let mut shown = 0;
            for e in 1..a.len() as u32 {
                let p = a.path(e);
                if b.lookup(&p).is_none() {
                    // count by the first two components below the root
                    let key: Vec<&str> = p.splitn(4, '\\').take(3).collect();
                    *only_a.entry(key.join("\\")).or_default() += 1;
                    if shown < 15 { eprintln!("  only via members: {p}"); shown += 1; }
                }
            }
            for (k, v) in only_a.iter().filter(|x| *x.1 > 50) { eprintln!("{v:>8} {k}"); }
            let mut shown = 0;
            for e in 1..b.len() as u32 {
                let p = b.path(e);
                if a.lookup(&p).is_none() && shown < 15 { eprintln!("  only via pool: {p}"); shown += 1; }
            }
        }
        Some("load") => {
            use searchform::index::store;
            eprintln!("start: {} MB", private_mb());
            let t = Instant::now();
            let mut idx = store::load(std::path::Path::new(&args[1])).unwrap();
            eprintln!("loaded {} entries ({} live) in {:.2?}: {} MB; names {} MB", idx.len(), idx.live, t.elapsed(), private_mb(), (idx.names.uniq.bytes.len() + idx.names.tail.bytes.len()) >> 20);
            let t = Instant::now();
            idx.compact();
            eprintln!("compacted in {:.2?}: {} MB", t.elapsed(), private_mb());
            let t = Instant::now();
            let built = sort::build(&idx, &sort::PRESORTED);
            eprintln!("orders built in {:.2?}: {} MB", t.elapsed(), private_mb());
            idx.sorts.install(built);
            eprintln!("installed: {} MB", private_mb());
            let all = Bits::ones(idx.len());
            let t = Instant::now();
            let v = sort::ordered(&idx, &all, sort::SortKey::Name, false);
            eprintln!("all by name {:.2?} ({}): {} MB", t.elapsed(), v.len(), private_mb());
        }
        Some("measure") => {
            // One saved index: load it, search, save it to args[2], load that and search again.
            //   probe measure <index.db> <copy.db> "query" "query@size" "query@date" "query@path" ...
            use searchform::index::store;
            let t = Instant::now();
            let mut idx = store::load(std::path::Path::new(&args[1])).unwrap();
            eprintln!("load {:.2?}: {} entries ({} live), private {} MB", t.elapsed(), idx.len(), idx.live, private_mb());
            if idx.wasteful() {
                let t = Instant::now();
                idx.compact(); // (as every start does)
                eprintln!("compact {:.2?}: private {} MB", t.elapsed(), private_mb());
            }
            let searches = |idx: &Index, label: &str| {
                for spec in &args[3..] {
                    let (q, key, desc) = match spec.rsplit_once('@') {
                        Some((q, "size")) => (q, sort::SortKey::Size, true),
                        Some((q, "date")) => (q, sort::SortKey::Mtime, true),
                        Some((q, "path")) => (q, sort::SortKey::Path, false),
                        _ => (spec.as_str(), sort::SortKey::Name, false),
                    };
                    let node = parse(q, Mods::default()).unwrap();
                    let (mut times, mut n) = (Vec::new(), 0);
                    for _ in 0..9 {
                        let t = Instant::now();
                        let hits = eval::run(idx, &node).unwrap();
                        let ids = sort::ordered(idx, &hits, key, desc);
                        times.push(t.elapsed());
                        n = ids.len();
                    }
                    times.sort();
                    eprintln!("{label} {spec:>26}: {n:>9}  median {:>9.2?}  best {:>9.2?}", times[4], times[0]);
                }
            };
            searches(&idx, "loaded  ");
            let out = std::path::Path::new(&args[2]);
            let t = Instant::now();
            store::save(&idx, out).unwrap();
            eprintln!("save {:.2?}: {} bytes", t.elapsed(), std::fs::metadata(out).unwrap().len());
            drop(idx);
            let t = Instant::now();
            let mut idx = store::load(out).unwrap();
            eprintln!("reload {:.2?}: private {} MB", t.elapsed(), private_mb());
            searches(&idx, "reloaded");
            let t = Instant::now();
            idx.push(0, b"new file", Meta::default());
            eprintln!("first new file {:.2?}: private {} MB", t.elapsed(), private_mb());
        }
        Some("profile") => {
            // Where a search's time goes: evaluating the hits, then putting them in order.
            use searchform::index::store;
            let mut idx = store::load(std::path::Path::new(&args[1])).unwrap();
            idx.compact();
            idx.sorts.install(sort::build(&idx, &sort::PRESORTED));
            for q in &args[2..] {
                let node = parse(q, Mods::default()).unwrap();
                let (mut te, mut to, mut n) = (Vec::new(), Vec::new(), 0);
                for _ in 0..9 {
                    let t = Instant::now();
                    let hits = eval::run(&idx, &node).unwrap();
                    te.push(t.elapsed());
                    let t = Instant::now();
                    let ids = sort::ordered(&idx, &hits, sort::SortKey::Name, false);
                    to.push(t.elapsed());
                    n = ids.len();
                }
                te.sort();
                to.sort();
                eprintln!("{q:>24}: {n:>9}  eval {:>8.2?}  order {:>8.2?}", te[4], to[4]);
            }
        }
        _ => eprintln!("probe walk <path> [threads] | probe search <path> <query>..."),
    }
}
