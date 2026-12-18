//! The running index: loads the saved index, indexes what isn't in it (whole volumes through their MFT when
//! that is allowed, else by listing folders; pools through their member disks), follows every volume's change
//! journal, lists changed folders again, keeps the sort orders fresh and saves.
//!
//! One thread (the updater) is the only writer of the index. Searches take the read lock and run in parallel
//! with each other and with everything but the short moments the updater applies a change.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};


use crate::fs::journal::{Journal, JournalError};
use crate::fs::scan::{self, Tree};
use crate::fs::volumes::{self, DRIVE_FIXED, DRIVE_REMOVABLE, Member};
use crate::fs::{mft, watch};
use crate::index::{ATTR_DIR, Index, Meta, Source, sort, store};
use crate::search::{Mods, Text, eval, parse};
use crate::win;

/// What to index.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Drive letters left out (`E:`).
    pub skip: Vec<String>,
    /// Folders indexed on their own (other file systems, network shares).
    pub folders: Vec<String>,
    /// Folders never indexed, with everything below them.
    pub exclude: Vec<String>,
    /// Index removable drives too.
    pub removable: bool,
}

/// One root to index and how.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// `C:`, `D:`, `\\server\share`, `E:\Photos`
    pub path: String,
    pub label: String,
    /// `\\?\Volume{guid}\` of a volume root.
    pub volume: Option<String>,
    /// A DrivePool pool's member folders.
    pub members: Vec<Member>,
    /// Journals to follow: (volume, folder on it that is this root).
    pub sources: Vec<(String, String)>,
}

impl Plan {
    pub fn pool(&self) -> bool {
        !self.members.is_empty()
    }
}

/// The roots `opts` asks for on this PC as it is now.
pub fn plan(opts: &Options) -> Vec<Plan> {
    let vols = volumes::volumes();
    let pools = volumes::pools(&vols);
    let skipped = |l: &str| opts.skip.iter().any(|s| s.trim_end_matches('\\').eq_ignore_ascii_case(l));
    let mut out = Vec::new();
    for v in &vols {
        let Some(letter) = v.letter() else { continue };
        let wanted = v.drive_type == DRIVE_FIXED || (opts.removable && v.drive_type == DRIVE_REMOVABLE);
        if !wanted || skipped(&letter) || v.fs.is_empty() {
            continue;
        }
        if v.pool {
            let Some(p) = pools.iter().find(|p| p.letter == letter) else { continue };
            out.push(Plan {
                path: letter,
                label: v.label.clone(),
                volume: None,
                members: p.members.clone(),
                sources: p.members.iter().map(|m| (m.volume.clone(), format!("\\{}", m.part))).collect(),
            });
        } else {
            let journal = matches!(v.fs.as_str(), "NTFS" | "ReFS");
            out.push(Plan {
                path: letter,
                label: v.label.clone(),
                volume: Some(v.guid.clone()),
                members: Vec::new(),
                sources: if journal { vec![(v.guid.clone(), String::new())] } else { Vec::new() },
            });
        }
    }
    for f in &opts.folders {
        let path = f.trim_end_matches('\\').to_string();
        if !path.is_empty() && !out.iter().any(|p| p.path.eq_ignore_ascii_case(&path)) {
            out.push(Plan { path, label: String::new(), volume: None, members: Vec::new(), sources: Vec::new() });
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    /// Read the volume's master file table (seconds).
    Mft,
    /// Listed folder by folder (no administrator rights).
    Folders,
}

/// A search request.
#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    pub text: String,
    /// A filter ANDed with the text, in plain search syntax (`audio:`, `folder:`); empty for none.
    pub filter: String,
    pub mods: Mods,
    pub sort: sort::SortKey,
    pub desc: bool,
}

#[derive(Default)]
pub struct Results {
    pub ids: sort::Ids,
    /// The index epoch the ids belong to.
    pub epoch: u64,
    /// The index's change count when searched.
    pub changes: u64,
    pub error: Option<String>,
    pub highlights: Vec<Text>,
    pub took: Duration,
}

/// What the window shows about indexing.
#[derive(Clone, Debug, Default)]
pub struct Status {
    pub loaded: bool,
    /// Roots being indexed, with entries read so far.
    pub indexing: Vec<(String, u64)>,
    pub methods: Vec<(String, Method)>,
    pub last_error: Option<String>,
}

enum Job {
    Dirty { folders: Vec<String>, position: Option<(String, String, i64)> },
    Indexed { plan: Plan, tree: Tree, sources: Vec<Source>, method: Method },
    Rescan(String),
    Reconfigure(Options),
    Save,
    Quit,
}

pub struct Engine {
    pub index: RwLock<Index>,
    /// When each sort key was last searched with (the updater keeps those orders folded).
    used: Mutex<HashMap<sort::SortKey, Instant>>,
    status: Mutex<Status>,
    progress: Mutex<HashMap<String, Arc<AtomicU64>>>,
    jobs: Mutex<Sender<Job>>,
    notify: Box<dyn Fn() + Send + Sync>,
    stop: AtomicBool,
    db: PathBuf,
    updater: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Engine {
    /// Starts the engine: loads `db`, then indexes and watches what `opts` asks for. `notify` is called (from
    /// any thread) whenever the index or the status changes.
    pub fn start(opts: Options, db: PathBuf, notify: Box<dyn Fn() + Send + Sync>) -> Arc<Engine> {
        let (tx, rx) = channel();
        let eng = Arc::new(Engine {
            index: RwLock::new(Index::new()),
            used: Mutex::new(HashMap::new()),
            status: Mutex::new(Status::default()),
            progress: Mutex::new(HashMap::new()),
            jobs: Mutex::new(tx),
            notify,
            stop: AtomicBool::new(false),
            db,
            updater: Mutex::new(None),
        });
        let e2 = eng.clone();
        let h = std::thread::Builder::new()
            .name("updater".into())
            .spawn(move || {
                win::background_thread();
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| updater(e2.clone(), rx, opts))).is_err() {
                    win::log("the index updater stopped after a panic");
                }
            })
            .expect("updater thread");
        *eng.updater.lock().unwrap() = Some(h);
        eng
    }

    fn send(&self, job: Job) {
        let _ = self.jobs.lock().unwrap_or_else(|p| p.into_inner()).send(job);
    }

    /// Saves and stops (waits for the updater).
    pub fn shutdown(&self) {
        self.send(Job::Quit);
        if let Some(h) = self.updater.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = h.join();
        }
    }

    pub fn reconfigure(&self, opts: Options) {
        self.send(Job::Reconfigure(opts));
    }

    /// Indexes this root again from scratch.
    pub fn rescan(&self, root: &str) {
        self.send(Job::Rescan(root.to_string()));
    }

    pub fn save_soon(&self) {
        self.send(Job::Save);
    }

    pub fn status(&self) -> Status {
        let mut s = self.status.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let progress = self.progress.lock().unwrap_or_else(|p| p.into_inner());
        s.indexing = progress.iter().map(|(k, v)| (k.clone(), v.load(Ordering::Relaxed))).collect();
        s.indexing.sort();
        s
    }

    fn set_status(&self, f: impl FnOnce(&mut Status)) {
        f(&mut self.status.lock().unwrap_or_else(|p| p.into_inner()));
        (self.notify)();
    }

    pub fn search(&self, q: &Query) -> Results {
        let t = Instant::now();
        self.used.lock().unwrap_or_else(|p| p.into_inner()).insert(q.sort, t);
        let node = match (parse(&q.text, q.mods), parse(&q.filter, Mods::default())) {
            (Ok(n), Ok(f)) => crate::search::Node::and(vec![f, n]),
            (Err(e), _) | (_, Err(e)) => return Results { error: Some(e), took: t.elapsed(), ..Default::default() },
        };
        let idx = self.index.read().unwrap_or_else(|p| p.into_inner());
        let mut r = Results { epoch: idx.epoch, changes: idx.changes, ..Default::default() };
        match eval::run(&idx, &node) {
            Ok(hits) => {
                r.ids = sort::ordered_for_search(&idx, &hits, q.sort, q.desc);
                node.highlights(&mut r.highlights);
            }
            Err(e) => r.error = Some(e),
        }
        r.took = t.elapsed();
        if std::env::var_os("SEARCHFORM_TRACE_MEM").is_some() {
            win::log(&format!("search {:?}: {} results in {:.1?}; {} MB", q.text, r.ids.len(), r.took, win::private_mb()));
        }
        r
    }
}

fn is_excluded(exclude: &[String], path: &[u8]) -> bool {
    exclude.iter().any(|x| {
        let x = x.trim_end_matches('\\').as_bytes();
        path.len() >= x.len()
            && path[..x.len()].eq_ignore_ascii_case(x)
            && (path.len() == x.len() || path[x.len()] == b'\\')
    })
}

/// Reads one volume (or one folder on it, for a pool member): its MFT when it can be opened, else folder by folder.
fn read_volume(volume: &str, part: Option<&str>, walk_path: &str, exclude: &[String], progress: &AtomicU64, stop: &AtomicBool) -> (Tree, Method) {
    // The MFT: directly when this process may open the volume (administrator), else through the service.
    let scan = match mft::VolumeDevice::open(volume) {
        Ok(dev) => Some(win::background_pool().install(|| mft::read(&dev, &|n| progress.store(n, Ordering::Relaxed)))),
        Err(_) => match mft::read_via_service(volume) {
            Err(e) if e.raw_os_error() == Some(2) => None, // no service
            r => Some(r),
        },
    };
    if let Some(scan) = scan {
        match scan {
            Ok(scan) => {
                let top = match part {
                    Some(p) => mft::find_folder(&scan, p),
                    None => Some(5),
                };
                if let Some(top) = top {
                    let mut t = mft::tree(&scan, top);
                    if part.is_none() {
                        // A pool member with a drive letter: its pool part shows through the pool.
                        if let Some(l) = t.listings.first_mut() {
                            let names = &l.names;
                            l.items.retain(|it| {
                                let n = &names[it.name_start as usize..(it.name_start + it.name_len) as usize];
                                !(n.len() > 9 && n[..9].eq_ignore_ascii_case(b"PoolPart."))
                            });
                        }
                    }
                    return (t, Method::Mft);
                }
            }
            Err(e) => win::log(&format!("MFT read of {volume} failed ({e}); listing folders instead")),
        }
    }
    let skip = |p: &[u8]| {
        is_excluded(exclude, p) || (part.is_none() && p.len() > walk_path.len() + 10 && {
            let rest = &p[walk_path.trim_end_matches('\\').len() + 1..];
            !rest.contains(&b'\\') && rest.len() > 9 && rest[..9].eq_ignore_ascii_case(b"PoolPart.")
        })
    };
    let t = scan::walk(walk_path.as_bytes(), 4, stop, progress, &skip);
    (t, Method::Folders)
}

fn index_root(eng: Arc<Engine>, plan: Plan, exclude: Vec<String>) {
    win::background_thread();
    let progress = Arc::new(AtomicU64::new(0));
    eng.progress.lock().unwrap_or_else(|p| p.into_inner()).insert(plan.path.clone(), progress.clone());
    (eng.notify)();
    // Journal positions first: changes made while reading are replayed afterwards.
    let sources: Vec<Source> = plan
        .sources
        .iter()
        .filter_map(|(vol, prefix)| {
            let j = Journal::open(vol).ok()?;
            Some(Source { volume: vol.clone(), prefix: prefix.clone(), journal_id: j.id, next_usn: j.next_usn })
        })
        .collect();
    let t = Instant::now();
    let (tree, method) = if plan.pool() {
        // Members are separate disks: read them at the same time, then join their trees.
        let parts: Vec<(Tree, Method)> = std::thread::scope(|sc| {
            let handles: Vec<_> = plan
                .members
                .iter()
                .map(|m| {
                    let (progress, stop) = (&progress, &eng.stop);
                    sc.spawn(move || {
                        win::background_thread();
                        let (mut t, method) = read_volume(&m.volume, Some(&m.part), &m.path(), &[], progress, stop);
                        // DrivePool's own bookkeeping folder in each pool part never shows in the pool.
                        if let Some(top) = t.listings.first_mut() {
                            let names = &top.names;
                            top.items.retain(|it| !names[it.name_start as usize..(it.name_start + it.name_len) as usize].eq_ignore_ascii_case(b".covefs"));
                        }
                        (t, method)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap_or((Tree::default(), Method::Folders))).collect()
        });
        let method = if parts.iter().all(|p| p.1 == Method::Mft) { Method::Mft } else { Method::Folders };
        (scan::merge(parts.into_iter().map(|p| p.0).collect()), method)
    } else if let Some(vol) = &plan.volume {
        read_volume(vol, None, &plan.path, &exclude, &progress, &eng.stop)
    } else {
        let skip = |p: &[u8]| is_excluded(&exclude, p);
        (scan::walk(plan.path.as_bytes(), 4, &eng.stop, &progress, &skip), Method::Folders)
    };
    win::log(&format!(
        "indexed {} ({} entries, {:?}, {} folders unreadable) in {:.1?}",
        plan.path,
        tree.entries,
        method,
        tree.failed,
        t.elapsed()
    ));
    if !eng.stop.load(Ordering::Relaxed) {
        eng.send(Job::Indexed { plan, tree, sources, method });
    }
}

/// Follows one journal and reports changed folders (full paths under `root`).
fn watch_journal(eng: Arc<Engine>, root: String, volume: String, prefix: String, start: Option<(u64, i64)>) {
    win::background_thread();
    let mut start = start;
    while !eng.stop.load(Ordering::Relaxed) {
        let mut j = match Journal::open(&volume) {
            Ok(j) => j,
            Err(JournalError::NotActive) => {
                win::log(&format!("{root}: no change journal on {volume}; watching the folder tree instead"));
                watch_tree(eng, root);
                return;
            }
            Err(e) => {
                win::log(&format!("{root}: can't open the journal of {volume}: {e:?}"));
                sleep_unless_stopped(&eng, Duration::from_secs(30));
                continue;
            }
        };
        let (id, mut usn) = match start.take() {
            Some((id, usn)) if id == j.id && usn >= j.first_usn => (id, usn),
            Some(_) => {
                // The journal was recreated or has moved past where the index stopped: read everything again.
                eng.send(Job::Rescan(root.clone()));
                (j.id, j.next_usn)
            }
            None => (j.id, j.next_usn),
        };
        loop {
            if eng.stop.load(Ordering::Relaxed) {
                return;
            }
            match j.read(id, usn) {
                Ok(b) => {
                    if b.next_usn == usn {
                        sleep_unless_stopped(&eng, Duration::from_millis(250));
                        continue;
                    }
                    let mut folders = Vec::new();
                    for f in &b.dirty_folders {
                        if let Some(p) = j.folder_path(*f) {
                            if p.len() >= prefix.len()
                                && p[..prefix.len()].eq_ignore_ascii_case(&prefix)
                                && (p.len() == prefix.len() || p.as_bytes()[prefix.len()] == b'\\')
                            {
                                folders.push(format!("{root}{}", &p[prefix.len()..]));
                            }
                        }
                    }
                    usn = b.next_usn;
                    eng.send(Job::Dirty { folders, position: Some((root.clone(), volume.clone(), usn)) });
                }
                Err(JournalError::Lost) => {
                    eng.send(Job::Rescan(root.clone()));
                    break; // reopen and start from the journal's current end
                }
                Err(e) => {
                    win::log(&format!("{root}: journal read failed: {e:?}"));
                    sleep_unless_stopped(&eng, Duration::from_secs(5));
                    break;
                }
            }
        }
    }
}

fn watch_tree(eng: Arc<Engine>, root: String) {
    win::background_thread();
    while !eng.stop.load(Ordering::Relaxed) {
        let e2 = eng.clone();
        let r2 = root.clone();
        let ok = watch::watch(&root, &eng.stop, &move |c| match c {
            watch::Change::Folders(f) => e2.send(Job::Dirty { folders: f, position: None }),
            watch::Change::Overflow => e2.send(Job::Rescan(r2.clone())),
        });
        if !ok {
            sleep_unless_stopped(&eng, Duration::from_secs(30));
        }
    }
}

fn sleep_unless_stopped(eng: &Engine, d: Duration) {
    let until = Instant::now() + d;
    while Instant::now() < until && !eng.stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn meta_differs(old: &Meta, new: &Meta) -> bool {
    let dir = new.attr & ATTR_DIR != 0;
    old.mtime != new.mtime || old.attr != new.attr || old.ctime != new.ctime || (!dir && old.size != new.size)
}

/// Lists one folder again and brings the index in line with it (new subfolders are read whole).
fn rescan_folder(eng: &Engine, path: &str, exclude: &[String]) {
    // The nearest folder the index has, at or above `path`.
    let found = {
        let idx = eng.index.read().unwrap_or_else(|p| p.into_inner());
        let mut p = path.trim_end_matches('\\');
        loop {
            if let Some(e) = idx.lookup(p) {
                if idx.is_dir(e) {
                    break Some((e, p.to_string()));
                }
            }
            match p.rfind('\\') {
                Some(i) => p = &p[..i],
                None => break None,
            }
        }
    };
    let Some((folder, fpath)) = found else { return };
    let mut buf = Vec::new();
    let listing = match scan::list_dir(fpath.as_bytes(), &mut buf) {
        Ok(l) => l,
        Err(e) => {
            // Gone (its parent's change will also arrive); anything else (access) leaves the index alone.
            if matches!(e.raw_os_error(), Some(2 | 3)) {
                let mut idx = eng.index.write().unwrap_or_else(|p| p.into_inner());
                if idx.parent[folder as usize] != crate::index::NONE {
                    idx.kill(folder);
                }
            }
            return;
        }
    };
    let existing: Vec<(Vec<u8>, u32, Meta)> = {
        let idx = eng.index.read().unwrap_or_else(|p| p.into_inner());
        idx.children(folder).map(|c| (idx.name(c).to_vec(), c, idx.meta(c))).collect()
    };
    let mut by_name: HashMap<&[u8], (u32, Meta)> = existing.iter().map(|(n, c, m)| (n.as_slice(), (*c, *m))).collect();
    let mut kills = Vec::new();
    let mut updates = Vec::new();
    let mut adds: Vec<(Vec<u8>, Meta, Option<Tree>)> = Vec::new();
    for it in &listing.items {
        let name = listing.name(it);
        let new_dir = it.meta.attr & ATTR_DIR != 0;
        match by_name.remove(name) {
            Some((id, old)) if (old.attr & ATTR_DIR != 0) == new_dir => {
                if meta_differs(&old, &it.meta) {
                    updates.push((id, it.meta));
                }
                continue;
            }
            Some((id, _)) => kills.push(id),
            None => {}
        }
        let mut child = fpath.as_bytes().to_vec();
        child.push(b'\\');
        child.extend_from_slice(name);
        if is_excluded(exclude, &child) {
            continue;
        }
        let tree = scan::descend(&it.meta).then(|| {
            let skip = |p: &[u8]| is_excluded(exclude, p);
            scan::walk(&child, 2, &eng.stop, &AtomicU64::new(0), &skip)
        });
        adds.push((name.to_vec(), it.meta, tree));
    }
    kills.extend(by_name.values().map(|(id, _)| *id));
    let own = scan::stat(fpath.as_bytes());
    if kills.is_empty() && updates.is_empty() && adds.is_empty() && own.is_none() {
        return;
    }
    let mut idx = eng.index.write().unwrap_or_else(|p| p.into_inner());
    if !idx.is_alive(folder) {
        return;
    }
    for k in kills {
        idx.kill(k);
    }
    for (id, m) in updates {
        idx.set_meta(id, m);
    }
    for (name, meta, tree) in adds {
        let c = idx.push(folder, &name, meta);
        if let Some(t) = tree {
            scan::add_tree(&mut idx, c, &t);
        }
    }
    if let Some(m) = own {
        if meta_differs(&idx.meta(folder), &m) {
            idx.set_meta(folder, m);
        }
    }
}

/// Rebuilds the presorted orders when many entries are waiting to be sorted per query (or, with `force`, when any
/// are: after a quiet spell, or a root was read).
/// Keeps the presorted orders current: folds what changed into them (one pass each, no full sort), or builds an
/// order that doesn't exist yet. With `all`, every order (a root was just read); else only those searched with in
/// the last ten minutes: an unused order just collects marks, which a search sorts in (and the next fold clears).
fn maintain_orders(eng: &Engine, all: bool, stale_for_long: bool) {
    // (key, searched with in the last ten seconds: someone is searching now)
    let keys: Vec<(sort::SortKey, bool)> = if all {
        sort::PRESORTED.iter().map(|k| (*k, true)).collect()
    } else {
        let used = eng.used.lock().unwrap_or_else(|p| p.into_inner());
        sort::PRESORTED
            .iter()
            .copied()
            .filter_map(|k| used.get(&k).filter(|t| t.elapsed() < Duration::from_secs(600)).map(|t| (k, t.elapsed() < Duration::from_secs(10))))
            .collect()
    };
    let t = Instant::now();
    let done: Vec<(sort::SortKey, sort::Order)> = win::background_pool().install(|| {
        let idx = eng.index.read().unwrap_or_else(|p| p.into_inner());
        let n = idx.len();
        let mut out = Vec::new();
        for (k, active) in keys {
            match idx.sorts.get(k) {
                None => out.extend(sort::build(&idx, &[k])),
                Some(_) => match idx.sorts.backlog_of(k, n) {
                    0 => {}
                    // A few thousand changes cost a search a few milliseconds to sort in: not worth a fold yet,
                    // unless someone is searching right now (then the order is kept clean, so a search for
                    // everything is the order itself).
                    b if !all && !active && b < 5000 && !stale_for_long => {}
                    // Most of it new (a root was just read): sorting it all beats placing each one.
                    b if b > n / 8 => out.extend(sort::build(&idx, &[k])),
                    _ => out.extend(sort::fold(&idx, k).map(|o| (k, o))),
                },
            }
        }
        out
    });
    if done.is_empty() {
        return;
    }
    let count = done.len();
    eng.index.write().unwrap_or_else(|p| p.into_inner()).sorts.install(done);
    if std::env::var_os("SEARCHFORM_TRACE_MEM").is_some() {
        win::log(&format!("{count} orders kept current in {:.1?}; {} MB", t.elapsed(), win::private_mb()));
    }
}

fn save(eng: &Engine) -> u64 {
    maintain_orders(eng, true, true);
    let idx = eng.index.read().unwrap_or_else(|p| p.into_inner());
    let t = Instant::now();
    match store::save(&idx, &eng.db) {
        Ok(()) => win::log(&format!("saved the index ({} entries) in {:.1?}; {} MB", idx.live, t.elapsed(), win::private_mb())),
        Err(e) => win::log(&format!("saving the index failed: {e}")),
    }
    idx.changes
}

fn updater(eng: Arc<Engine>, rx: Receiver<Job>, mut opts: Options) {
    // The saved index, made compact (dead entries out, path order back) before anyone searches it.
    let t = Instant::now();
    match store::load(&eng.db) {
        Ok(mut idx) => {
            // Dead entries out only when they are many (compacting renumbers, but keeps the saved orders).
            if idx.live + idx.len() / 10 < idx.len() {
                idx.compact();
            }
            let missing: Vec<sort::SortKey> = sort::PRESORTED.iter().copied().filter(|k| idx.sorts.get(*k).is_none()).collect();
            if !missing.is_empty() {
                let built = win::background_pool().install(|| sort::build(&idx, &missing));
                idx.sorts.install(built);
            }
            idx.epoch += 1;
            win::log(&format!("loaded the index ({} entries) in {:.1?}; {} MB", idx.live, t.elapsed(), win::private_mb()));
            *eng.index.write().unwrap_or_else(|p| p.into_inner()) = idx;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => win::log(&format!("the saved index can't be used ({e}); indexing again")),
    }
    eng.set_status(|s| s.loaded = true);
    win::log(&format!("ready: {} MB", win::private_mb()));

    let mut plans = plan(&opts);
    let mut watching: BTreeSet<String> = BTreeSet::new();
    let mut running: BTreeSet<String> = BTreeSet::new();
    start_plans(&eng, &plans, &opts, &mut watching, &mut running);

    let mut pending: BTreeSet<String> = BTreeSet::new();
    let mut positions: HashMap<(String, String), i64> = HashMap::new();
    let mut first_pending: Option<Instant> = None;
    let mut last_event = Instant::now();
    let mut saved_changes = eng.index.read().unwrap_or_else(|p| p.into_inner()).changes;
    let mut last_save = Instant::now();
    let mut last_orders = Instant::now();
    let mut last_fold = Instant::now();
    loop {
        let job = rx.recv_timeout(Duration::from_millis(100));
        match job {
            Ok(Job::Dirty { folders, position }) => {
                pending.extend(folders);
                if let Some((root, vol, usn)) = position {
                    positions.insert((root, vol), usn);
                }
                first_pending.get_or_insert_with(Instant::now);
                last_event = Instant::now();
            }
            Ok(Job::Indexed { plan, tree, sources, method }) => {
                {
                    let mut idx = eng.index.write().unwrap_or_else(|p| p.into_inner());
                    if let Some(i) = idx.roots.iter().position(|r| r.path.eq_ignore_ascii_case(&plan.path)) {
                        let old = idx.roots.remove(i);
                        idx.kill(old.entry);
                    }
                    let meta = scan::stat(format!("{}\\", plan.path).as_bytes()).unwrap_or_default();
                    let e = idx.add_root(&plan.path, meta);
                    scan::add_tree(&mut idx, e, &tree);
                    let root = idx.roots.last_mut().unwrap();
                    root.sources = sources;
                    root.pool = plan.pool();
                    for x in &opts.exclude {
                        if let Some(dead) = idx.lookup(x) {
                            if dead != e {
                                idx.kill(dead);
                            }
                        }
                    }
                }
                drop(tree);
                running.remove(&plan.path);
                eng.progress.lock().unwrap_or_else(|p| p.into_inner()).remove(&plan.path);
                eng.set_status(|s| {
                    s.methods.retain(|m| m.0 != plan.path);
                    s.methods.push((plan.path.clone(), method));
                });
                maintain_orders(&eng, true, true);
                (eng.notify)();
                if running.is_empty() {
                    saved_changes = save(&eng);
                    last_save = Instant::now();
                }
            }
            Ok(Job::Rescan(root)) => {
                if let Some(p) = plans.iter().find(|p| p.path.eq_ignore_ascii_case(&root)) {
                    if running.insert(p.path.clone()) {
                        let (e2, p2, x) = (eng.clone(), p.clone(), opts.exclude.clone());
                        std::thread::spawn(move || index_root(e2, p2, x));
                    }
                }
            }
            Ok(Job::Reconfigure(new)) => {
                opts = new;
                plans = plan(&opts);
                {
                    // Roots no longer wanted go.
                    let mut idx = eng.index.write().unwrap_or_else(|p| p.into_inner());
                    let gone: Vec<u32> = idx
                        .roots
                        .iter()
                        .filter(|r| !plans.iter().any(|p| p.path.eq_ignore_ascii_case(&r.path)))
                        .map(|r| r.entry)
                        .collect();
                    for e in gone {
                        idx.kill(e);
                    }
                    idx.roots.retain(|r| plans.iter().any(|p| p.path.eq_ignore_ascii_case(&r.path)));
                }
                (eng.notify)();
                start_plans(&eng, &plans, &opts, &mut watching, &mut running);
            }
            Ok(Job::Save) => {
                saved_changes = save(&eng);
                last_save = Instant::now();
            }
            Ok(Job::Quit) | Err(RecvTimeoutError::Disconnected) => {
                eng.stop.store(true, Ordering::Relaxed);
                if !pending.is_empty() {
                    apply_pending(&eng, &mut pending, &mut positions, &opts.exclude);
                }
                if eng.index.read().unwrap_or_else(|p| p.into_inner()).changes != saved_changes {
                    save(&eng);
                }
                return;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        // Changed folders: after a quiet moment, or every second while changes keep coming. When nobody has
        // searched for a minute, every five seconds: a folder that keeps changing is then listed once, not ten times.
        let idle = eng.used.lock().unwrap_or_else(|p| p.into_inner()).values().all(|t| t.elapsed() > Duration::from_secs(60));
        let (quiet, most) = if idle { (Duration::from_secs(2), Duration::from_secs(5)) } else { (Duration::from_millis(200), Duration::from_secs(1)) };
        if let Some(first) = first_pending {
            if last_event.elapsed() > quiet || first.elapsed() > most {
                apply_pending(&eng, &mut pending, &mut positions, &opts.exclude);
                first_pending = None;
                (eng.notify)();
            }
        }
        // Orders in use: folded when many changes wait, or every 30 seconds; looked at every two seconds.
        if last_orders.elapsed() > Duration::from_secs(2) {
            let long = last_fold.elapsed() > Duration::from_secs(30);
            maintain_orders(&eng, false, long);
            if long {
                last_fold = Instant::now();
            }
            last_orders = Instant::now();
        }
        if last_save.elapsed() > Duration::from_secs(2 * 3600) && running.is_empty() {
            let changes = eng.index.read().unwrap_or_else(|p| p.into_inner()).changes;
            if changes != saved_changes {
                saved_changes = save(&eng);
            }
            last_save = Instant::now();
        }
    }
}

fn apply_pending(eng: &Engine, pending: &mut BTreeSet<String>, positions: &mut HashMap<(String, String), i64>, exclude: &[String]) {
    // Parents sort before their children, so a new folder is read once, by its parent's listing.
    let folders: Vec<String> = std::mem::take(pending).into_iter().collect();
    if std::env::var_os("SEARCHFORM_TRACE_MEM").is_some() {
        win::log(&format!("rescanning {} folders; {} MB", folders.len(), win::private_mb()));
    }
    for f in &folders {
        if !is_excluded(exclude, f.as_bytes()) {
            rescan_folder(eng, f, exclude);
        }
    }
    // The index is now current up to these journal positions.
    let mut idx = eng.index.write().unwrap_or_else(|p| p.into_inner());
    for ((root, vol), usn) in positions.drain() {
        if let Some(r) = idx.roots.iter_mut().find(|r| r.path.eq_ignore_ascii_case(&root)) {
            if let Some(s) = r.sources.iter_mut().find(|s| s.volume == vol) {
                s.next_usn = s.next_usn.max(usn);
            }
        }
    }
}

/// Starts indexing roots the index doesn't have (or has from a journal that can't bring it up to date), and
/// starts watching each root once.
fn start_plans(eng: &Arc<Engine>, plans: &[Plan], opts: &Options, watching: &mut BTreeSet<String>, running: &mut BTreeSet<String>) {
    for p in plans {
        let saved = {
            let idx = eng.index.read().unwrap_or_else(|p| p.into_inner());
            idx.roots.iter().find(|r| r.path.eq_ignore_ascii_case(&p.path)).cloned()
        };
        // Watchers first, so nothing that happens while a root is read goes unseen.
        if watching.insert(p.path.clone()) {
            if p.sources.is_empty() {
                let (e2, root) = (eng.clone(), p.path.clone());
                std::thread::spawn(move || watch_tree(e2, root));
            }
            for (vol, prefix) in &p.sources {
                let start = saved
                    .as_ref()
                    .and_then(|r| r.sources.iter().find(|s| &s.volume == vol))
                    .map(|s| (s.journal_id, s.next_usn));
                let (e2, root, v, px) = (eng.clone(), p.path.clone(), vol.clone(), prefix.clone());
                std::thread::Builder::new()
                    .name(format!("journal {}", p.path))
                    .spawn(move || watch_journal(e2, root, v, px, start))
                    .ok();
            }
        }
        let complete = saved.as_ref().is_some_and(|r| r.sources.len() == p.sources.len());
        if !complete && running.insert(p.path.clone()) {
            let (e2, p2, x) = (eng.clone(), p.clone(), opts.exclude.clone());
            std::thread::spawn(move || index_root(e2, p2, x));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusions() {
        let ex = vec![r"C:\Windows\WinSxS".to_string(), r"d:\temp\".to_string()];
        assert!(is_excluded(&ex, br"C:\Windows\WinSxS"));
        assert!(is_excluded(&ex, br"c:\windows\winsxs\x86"));
        assert!(!is_excluded(&ex, br"C:\Windows\WinSxS2"));
        assert!(is_excluded(&ex, br"D:\Temp\a"));
        assert!(!is_excluded(&ex, br"D:\Tempest"));
    }

    /// The whole engine on a temp folder: index, search, see a new file through the watcher, save, load.
    #[test]
    fn indexes_and_follows_a_folder() {
        let dir = std::env::temp_dir().join(format!("sf-engine-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("alpha.txt"), b"a").unwrap();
        let db = dir.with_extension("db");
        let opts = Options { skip: ('A'..='Z').map(|c| format!("{c}:")).collect(), folders: vec![dir.to_string_lossy().into_owned()], ..Default::default() };
        let q = |text: &str| Query { text: text.into(), filter: String::new(), mods: Mods::default(), sort: sort::SortKey::Name, desc: false };
        let wait = |eng: &Engine, text: &str, n: usize| {
            for _ in 0..100 {
                if eng.search(&q(text)).ids.len() == n {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            false
        };
        let eng = Engine::start(opts.clone(), db.clone(), Box::new(|| {}));
        assert!(wait(&eng, "alpha", 1), "indexed");
        std::fs::write(dir.join("sub").join("beta.txt"), b"bb").unwrap();
        assert!(wait(&eng, "beta", 1), "a new file shows up");
        std::fs::remove_file(dir.join("sub").join("alpha.txt")).unwrap();
        assert!(wait(&eng, "alpha", 0), "a deleted file goes");
        eng.shutdown();
        let eng = Engine::start(opts, db.clone(), Box::new(|| {}));
        assert!(wait(&eng, "beta", 1), "loaded from the saved index");
        eng.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&db);
    }
}
