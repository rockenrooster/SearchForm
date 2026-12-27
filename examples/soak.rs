//! Reliability: random changes to a folder while an engine indexes it, with clean restarts, kills and changes made
//! while it is closed; after each round the index is compared with the disk (every name, kind and size, and every
//! file's date), and a few searches with it.
//!
//!   cargo run --release --example soak -- <folder> [rounds] [folder|drive] [seed,seed...]
//!
//! The folder (its name must start with `soak`) is emptied first. It is a root of its own, watched for changes, or
//! with `drive` its whole drive is indexed, kept current through the change journal, and only its part is compared.
//! Several seeds run at the same time, each in a folder of its own beside it.
//!
//! One difference is Windows' own: a file with several names (hard links), changed by one of them, is listed as it was in
//! the folders of the others until something opens it there, and no change is reported for that. The sizes and dates of
//! such files may be older ones; everything else about them has to be right, and all of any other file.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::time::{Duration, Instant};

use searchform::engine::{Engine, Options, Query};
use searchform::fs::scan;
use searchform::index::sort::SortKey;
use searchform::index::{ATTR_DIR, Index, Meta};
use searchform::search::Mods;

/// Relative path to (is a folder, size, date in seconds; a folder's own size and date change with its contents).
type Files = BTreeMap<String, (bool, u64, u32)>;

fn part(idx: &Index, folder: &str) -> Files {
    let Some(top) = idx.lookup(folder) else { return Files::new() };
    let skip = idx.path(top).len() + 1;
    let file = |e: u32| {
        let d = idx.is_dir(e);
        (idx.path(e)[skip..].to_string(), (d, if d { 0 } else { idx.size(e) }, if d { 0 } else { idx.mtime[e as usize] }))
    };
    idx.below(top)[1..].iter().map(|&e| file(e)).collect()
}

fn on_disk(folder: &str) -> Files {
    let tree = scan::walk(folder.as_bytes(), 4, &AtomicBool::new(false), &AtomicU64::new(0), &|_| false);
    let mut idx = Index::new();
    let r = idx.add_root(folder, Meta { attr: ATTR_DIR, ..Default::default() });
    scan::add_tree(&mut idx, r, &tree);
    part(&idx, folder)
}

/// How many names (hard links) a file has.
fn links(path: &str) -> u32 {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle};
    let mut i = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: an open handle and a struct out-parameter.
    let ask = |f: std::fs::File| unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut i) };
    let _ = std::fs::OpenOptions::new().access_mode(0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path).map(ask);
    i.nNumberOfLinks
}

/// The engine side: answers `check` and `quit` on its standard input.
fn child(folder: &str, drive: bool, db: &Path) {
    let letter = &folder[..2];
    let skip = ('A'..='Z').map(|c| format!("{c}:")).filter(|l| !(drive && l.eq_ignore_ascii_case(letter))).collect();
    let opts = Options { skip, folders: if drive { Vec::new() } else { vec![folder.to_string()] }, ..Default::default() };
    let t = Instant::now();
    let eng = Engine::start(opts, db.to_path_buf(), Box::new(|| {}));
    while !eng.status().loaded || !eng.status().indexing.is_empty() || eng.index.read().unwrap().lookup(folder).is_none() {
        std::thread::sleep(Duration::from_millis(20));
        if t.elapsed() > Duration::from_secs(120) {
            println!("BAD no index after 2 minutes");
            return;
        }
    }
    println!("ready {:.1?}", t.elapsed());
    // Do searches find the names there are now (those with an accent also without it)?
    let searches = |disk: &Files| {
        [("uber", "\u{fc}ber"), ("img_", "img_"), ("*.JPG5", ".jpg5"), ("x?y*", "x y")].iter().all(|(search, part)| {
            let q = Query { text: format!("{folder}\\ {search}"), filter: String::new(), mods: Mods::default(), sort: SortKey::Name, desc: false, refresh: false };
            let want = disk.keys().filter(|k| k.rsplit('\\').next().unwrap().to_lowercase().contains(part)).count();
            eng.search(&q).ids.len() == want
        })
    };
    for line in std::io::stdin().lock().lines() {
        match line.unwrap_or_default().as_str() {
            "check" => {
                let t = Instant::now();
                loop {
                    let disk = on_disk(folder);
                    let ours = part(&eng.index.read().unwrap(), folder);
                    let late = t.elapsed() > Duration::from_secs(5);
                    // (Only looked for when everything else has had its time: it opens those files.)
                    let linked = |(k, v): (&String, &(bool, u64, u32))| ours.get(k) == Some(v) || (!v.0 && ours.get(k).is_some_and(|o| !o.0) && links(&format!("{folder}\\{k}")) > 1);
                    if (disk == ours || late && disk.len() == ours.len() && disk.iter().all(linked)) && searches(&disk) {
                        let odd = disk.iter().filter(|(k, v)| ours.get(*k) != Some(v)).count();
                        println!("ok {} in {:.1?}{}", ours.len(), t.elapsed(), if odd > 0 { format!(" ({odd} with other names are listed as they were)") } else { String::new() });
                        break;
                    }
                    if t.elapsed() > Duration::from_secs(30) {
                        let missing: Vec<_> = disk.iter().filter(|(k, v)| ours.get(*k) != Some(v)).take(5).map(|(k, v)| (k, v, links(&format!("{folder}\\{k}")))).collect();
                        let extra: Vec<_> = ours.iter().filter(|(k, v)| disk.get(*k) != Some(v)).take(5).collect();
                        println!("BAD disk {} index {}; on disk only {missing:?}; in the index only {extra:?}", disk.len(), ours.len());
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            "quit" => {
                let t = Instant::now();
                eng.shutdown();
                println!("bye {:.1?}", t.elapsed());
                return;
            }
            _ => {}
        }
        std::io::stdout().flush().unwrap();
    }
}

/// xorshift64*: the same seed gives the same changes.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n.max(1)
    }
}

const NAMES: [&str; 10] = ["a", "B", "x y", "notes.txt", "IMG_0001.JPG", "\u{fc}ber.doc", "\u{65e5}\u{672c}", "long name with several words in it.mkv", ".hidden", "a;b"];

fn walk(root: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut dirs, mut files, mut todo) = (vec![root.to_path_buf()], Vec::new(), vec![root.to_path_buf()]);
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                dirs.push(p.clone());
                todo.push(p);
            } else {
                files.push(p);
            }
        }
    }
    (dirs, files)
}

/// Random changes, some in bursts. Those that can't be done (a name taken) are just skipped.
fn churn(rng: &mut Rng, root: &Path, steps: usize) {
    let (mut dirs, mut files) = walk(root);
    for step in 0..steps {
        if step % 10 == 9 {
            (dirs, files) = walk(root);
        }
        let name = |r: &mut Rng| format!("{}{}", NAMES[r.below(NAMES.len())], r.below(40));
        let dir = dirs[rng.below(dirs.len())].clone();
        let any = |r: &mut Rng, v: &[PathBuf]| v.get(r.below(v.len())).cloned();
        let file = any(rng, &files);
        let sub = any(rng, &dirs[1..]);
        match rng.below(14) {
            0..=3 => {
                let _ = std::fs::write(dir.join(name(rng)), vec![b'x'; rng.below(5000)]);
            }
            4 | 5 => {
                if let Some(f) = file {
                    let _ = std::fs::OpenOptions::new().append(true).open(&f).and_then(|mut f| f.write_all(&vec![b'y'; rng.below(300) + 1]));
                }
            }
            6 => {
                if let Some(f) = file {
                    let _ = std::fs::remove_file(f);
                }
            }
            7 => {
                let _ = std::fs::create_dir_all(dir.join(name(rng)).join(name(rng)));
            }
            8 => {
                if let Some(f) = file {
                    let to = any(rng, &dirs).unwrap_or(dir).join(name(rng));
                    let _ = std::fs::rename(f, to);
                }
            }
            9 => {
                if let Some(d) = sub {
                    let to = any(rng, &dirs).filter(|t| !t.starts_with(&d)).unwrap_or(dir).join(name(rng));
                    let _ = std::fs::rename(d, to);
                }
            }
            // Two folders trade names, as when a new version replaces the old one.
            10 => {
                if let (Some(a), Some(b)) = (sub, any(rng, &dirs[1..]))
                    && !a.starts_with(&b)
                    && !b.starts_with(&a)
                {
                    let t = a.with_file_name("swapping");
                    let _ = std::fs::rename(&a, &t).and_then(|()| std::fs::rename(&b, &a)).and_then(|()| std::fs::rename(&t, &b));
                    let _ = std::fs::rename(&t, &a);
                }
            }
            // Deleted and made again empty at once (a build folder).
            11 => {
                if let Some(d) = sub.filter(|d| d.components().count() > root.components().count() + 1) {
                    let _ = std::fs::remove_dir_all(&d);
                    if rng.below(2) == 0 {
                        let _ = std::fs::create_dir(&d);
                    }
                }
            }
            12 => {
                let d = dir.join(format!("burst{}", rng.below(5)));
                let _ = std::fs::create_dir_all(&d);
                for i in 0..200 {
                    let _ = std::fs::write(d.join(format!("f{i}.tmp")), b"1");
                }
                for i in (0..200).step_by(2) {
                    let _ = std::fs::remove_file(d.join(format!("f{i}.tmp")));
                }
            }
            _ => {
                if let Some(f) = file {
                    let _ = std::fs::hard_link(f, dir.join(name(rng)));
                }
            }
        }
        if rng.below(8) == 0 {
            std::thread::sleep(Duration::from_millis(rng.below(40) as u64));
        }
    }
}

struct Running {
    child: Child,
    input: ChildStdin,
    output: std::io::BufReader<ChildStdout>,
}

impl Running {
    fn start(folder: &str, drive: bool, db: &Path) -> Running {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["child", folder, if drive { "drive" } else { "folder" }, &db.to_string_lossy()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (input, output) = (child.stdin.take().unwrap(), std::io::BufReader::new(child.stdout.take().unwrap()));
        let mut r = Running { child, input, output };
        println!("    start: {}", r.line());
        r
    }

    fn line(&mut self) -> String {
        let mut s = String::new();
        let _ = self.output.read_line(&mut s);
        if s.is_empty() { "BAD it ended".into() } else { s.trim_end().to_string() }
    }

    fn ask(&mut self, what: &str) -> String {
        let _ = writeln!(self.input, "{what}");
        self.line()
    }

    fn end(mut self) {
        let _ = self.child.wait();
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "child") {
        // Its log beside the test's index, not in the real one.
        // SAFETY: before any other thread exists.
        unsafe { std::env::set_var("SEARCHFORM_DATA", Path::new(&args[3]).parent().unwrap()) };
        return child(&args[1], args[2] == "drive", Path::new(&args[3]));
    }
    let folder = PathBuf::from(args.first().expect("a folder")).components().collect::<PathBuf>();
    assert!(folder.file_name().is_some_and(|n| n.to_string_lossy().starts_with("soak")), "the folder's name must start with soak: it is emptied");
    let rounds: usize = args.get(1).and_then(|r| r.parse().ok()).unwrap_or(10);
    let drive = args.get(2).is_some_and(|a| a == "drive");
    if let Some(seeds) = args.get(3).filter(|s| s.contains(',')) {
        let runs: Vec<Child> = seeds
            .split(',')
            .map(|seed| {
                let own = format!("{}-{seed}", folder.to_string_lossy());
                Command::new(std::env::current_exe().unwrap()).args([&own, &args[1], &args[2], seed]).stdout(Stdio::piped()).spawn().unwrap()
            })
            .collect();
        // (Their output is read at the same time: one that isn't read stops once a pipe is full.)
        let reads: Vec<_> = runs.into_iter().map(|c| std::thread::spawn(move || c.wait_with_output().unwrap())).collect();
        let mut failed = false;
        for out in reads.into_iter().map(|r| r.join().unwrap()) {
            print!("{}", String::from_utf8_lossy(&out.stdout));
            failed |= !out.status.success();
        }
        std::process::exit(failed as i32);
    }
    let seed = args.get(3).and_then(|s| s.parse().ok()).unwrap_or_else(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs());
    let db = folder.with_extension("db");
    let _ = std::fs::remove_dir_all(&folder);
    let _ = std::fs::remove_file(&db);
    std::fs::create_dir_all(&folder).unwrap();
    println!("{} rounds in {} ({}), seed {seed}", rounds, folder.display(), if drive { "its drive, through the journal" } else { "as a folder of its own" });
    let mut rng = Rng(seed | 1);
    let path = folder.to_string_lossy().into_owned();
    churn(&mut rng, &folder, 150);
    let (t, mut bad) = (Instant::now(), 0);
    let mut run = Running::start(&path, drive, &db);
    let mut check = |run: &mut Running, what: &str| {
        let r = run.ask("check");
        if !r.starts_with("ok") {
            bad += 1;
        }
        println!("    {what}: {r}");
    };
    for round in 1..=rounds {
        churn(&mut rng, &folder, 120);
        check(&mut run, &format!("round {round}, after changes"));
        match rng.below(4) {
            0 => {}
            1 => {
                println!("    quit: {}", run.ask("quit"));
                run.end();
                churn(&mut rng, &folder, 120);
                run = Running::start(&path, drive, &db);
                check(&mut run, &format!("round {round}, changes while closed"));
            }
            2 => {
                let _ = run.child.kill();
                run.end();
                run = Running::start(&path, drive, &db);
                check(&mut run, &format!("round {round}, killed"));
            }
            _ => {
                // Killed in the middle of changes, possibly while it saves.
                let _ = writeln!(run.input, "quit");
                churn(&mut rng, &folder, 40);
                let _ = run.child.kill();
                run.end();
                churn(&mut rng, &folder, 80);
                run = Running::start(&path, drive, &db);
                check(&mut run, &format!("round {round}, killed while it saved"));
            }
        }
    }
    println!("    quit: {}", run.ask("quit"));
    run.end();
    let _ = std::fs::remove_dir_all(&folder);
    let _ = std::fs::remove_file(&db);
    println!("{} of the checks failed, in {:.1?}", bad, t.elapsed());
    if bad > 0 {
        std::process::exit(1);
    }
}
