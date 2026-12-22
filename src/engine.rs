//! The running index: loads the saved index, indexes what isn't in it (whole volumes through their MFT when
//! that is allowed, else by listing folders; pools through their member disks), follows every volume's change
//! journal, lists changed folders again, keeps the sort orders fresh and saves.
//!
//! One thread (the updater) is the only writer of the index. Searches take the read lock and run in parallel
//! with each other and with everything but the short moments the updater applies a change.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use crate::fs::journal::{Journal, JournalError};
use crate::fs::scan::{self, Tree};
use crate::fs::volumes::{self, DRIVE_FIXED, DRIVE_REMOVABLE, Member};
use crate::fs::{mft, watch};
use crate::index::{ATTR_DIR, Index, Meta, NONE, Root, Source, eq_fold, secs, sort, store, wtf8_lossy};
use crate::search::{Mods, Text, eval, parse};
use crate::win;

/// What to index.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Drive letters left out (`E:`).
    pub skip: Vec<String>,
    /// Folders indexed on their own (other file systems, network shares).
    pub folders: Vec<String>,
    /// Folders never indexed, with everything below them: paths, or names (`node_modules`) wherever they are.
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
            // (ReFS has a journal too, but its records are of another version, which nothing here reads: it is
            // watched as a drive without one.)
            let journal = v.fs == "NTFS";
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
        // (One on a drive, or in a folder, that is indexed anyway is in there already.)
        if !path.is_empty() && !out.iter().any(|p| is_under(path.as_bytes(), p.path.as_bytes())) {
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
    /// Roots that couldn't be read, or not whole (an offline share, no access, a pool's disk); tried again later.
    pub unread: Vec<String>,
    /// The DrivePool pools that are indexed.
    pub pools: Vec<Plan>,
}

/// On which of its pool's disks a file or folder really is: the disk's label and the path there. (This asks the disks:
/// one that sleeps takes seconds to wake.)
pub fn disks_of(pool: &Plan, path: &str) -> Vec<(String, String)> {
    let rest = &path[pool.path.len()..];
    let there = pool.members.iter().map(|m| (m.label.clone(), format!("{}{rest}", m.path())));
    there.filter(|(_, p)| scan::stat(p.as_bytes()).is_some()).collect()
}

enum Job {
    /// Under `root`: folders to list again, folders renamed into their names, and how far one of its journals has been
    /// read (volume, USN).
    Dirty { root: String, folders: Vec<String>, fresh: Vec<String>, position: Option<(String, i64)> },
    /// A root read whole; `partial`: it, or a pool's disk, couldn't be.
    Indexed { plan: Plan, tree: Tree, sources: Vec<Source>, method: Method, partial: bool },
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

    fn read(&self) -> RwLockReadGuard<'_, Index> {
        self.index.read().unwrap_or_else(|p| p.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, Index> {
        self.index.write().unwrap_or_else(|p| p.into_inner())
    }

    /// Saves and stops (waits for the updater). A drive being read stops at once; the next start reads it.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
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

/// Is this in a folder never to index: one given by its path, or any of a name (`node_modules`)?
fn is_excluded(exclude: &[String], path: &[u8]) -> bool {
    exclude.iter().any(|x| match folder_name(x) {
        Some(name) => path.split(|&b| b == b'\\').any(|part| eq_fold(part, name.as_bytes())),
        None => is_under(path, x.trim_end_matches('\\').as_bytes()),
    })
}

/// A folder never to index that is given by its name alone.
fn folder_name(x: &str) -> Option<&str> {
    (!x.is_empty() && !x.contains(['\\', '/', ':'])).then_some(x)
}

/// The entries of the folders never to index that are in the index.
fn excluded_entries<'a>(idx: &Index, exclude: impl Iterator<Item = &'a String>) -> Vec<u32> {
    let mut out = Vec::new();
    let mut names = Vec::new();
    for x in exclude {
        match folder_name(x) {
            Some(name) => names.push(name.as_bytes()),
            None => out.extend(idx.lookup(x)),
        }
    }
    if !names.is_empty() {
        out.extend((0..idx.len() as u32).filter(|&e| idx.is_dir(e) && names.iter().any(|n| eq_fold(idx.name(e), n))));
    }
    out.retain(|&e| idx.parent[e as usize] != NONE); // never a whole drive
    out
}

/// Is `path` the folder `root` or something in it (without case)?
fn is_under(path: &[u8], root: &[u8]) -> bool {
    path.len() >= root.len() && path[..root.len()].eq_ignore_ascii_case(root) && (path.len() == root.len() || path[root.len()] == b'\\')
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
                            l.items.retain(|it| !scan::is_pool_part(&names[it.name_start as usize..(it.name_start + it.name_len) as usize]));
                        }
                    }
                    return (t, Method::Mft);
                }
            }
            Err(e) => win::log(&format!("MFT read of {volume} failed ({e}); listing folders instead")),
        }
    }
    let skip = |p: &[u8]| {
        is_excluded(exclude, p) || (part.is_none() && {
            let rest = p.get(walk_path.trim_end_matches('\\').len() + 1..).unwrap_or_default();
            !rest.contains(&b'\\') && scan::is_pool_part(rest)
        })
    };
    let t = scan::walk(walk_path.as_bytes(), 4, stop, progress, &skip);
    (t, Method::Folders)
}

/// Where a root's journals are now.
fn journal_positions(plan: &Plan) -> Vec<Source> {
    let position = |(vol, prefix): &(String, String)| {
        let j = Journal::open(vol).ok()?;
        Some(Source { volume: vol.clone(), prefix: prefix.clone(), journal_id: j.id, next_usn: j.next_usn })
    };
    plan.sources.iter().filter_map(position).collect()
}

/// Reads a root whole. `from`: the journal positions its watchers started at, else they are taken now; either way
/// before reading, and what is reported changed from there on waits until the root is in (see [`Updater`]).
fn index_root(eng: Arc<Engine>, plan: Plan, exclude: Vec<String>, from: Option<Vec<Source>>) {
    win::background_thread();
    let progress = Arc::new(AtomicU64::new(0));
    eng.progress.lock().unwrap_or_else(|p| p.into_inner()).insert(plan.path.clone(), progress.clone());
    (eng.notify)();
    let sources = from.unwrap_or_else(|| journal_positions(&plan));
    let t = Instant::now();
    let (tree, method, partial) = if plan.pool() {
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
            let unread = || (Tree { failed: 1, ..Default::default() }, Method::Folders);
            handles.into_iter().map(|h| h.join().unwrap_or_else(|_| unread())).collect()
        });
        let method = if parts.iter().all(|p| p.1 == Method::Mft) { Method::Mft } else { Method::Folders };
        let partial = parts.iter().any(|p| p.0.unread());
        (scan::merge(parts.into_iter().map(|p| p.0).collect()), method, partial)
    } else {
        let (tree, method) = if let Some(vol) = &plan.volume {
            read_volume(vol, None, &plan.path, &exclude, &progress, &eng.stop)
        } else {
            let skip = |p: &[u8]| is_excluded(&exclude, p);
            (scan::walk(plan.path.as_bytes(), 4, &eng.stop, &progress, &skip), Method::Folders)
        };
        let partial = tree.unread();
        (tree, method, partial)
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
        eng.send(Job::Indexed { plan, tree, sources, method, partial });
    }
}

/// Follows one journal from `start` (else from its end) and reports what changed under `root`.
fn watch_journal(eng: Arc<Engine>, root: String, volume: String, prefix: String, start: Option<(u64, i64)>) {
    win::background_thread();
    let mut start = start;
    // A folder's path on the volume as a path under the root, if it shows there: for a pool what is in its part on
    // this disk, for a drive everything but the pool parts on it (the pool has those).
    let under = |p: &str| {
        let shows = if prefix.is_empty() {
            !p.trim_start_matches('\\').split('\\').next().is_some_and(|top| scan::is_pool_part(top.as_bytes()))
        } else {
            is_under(p.as_bytes(), prefix.as_bytes())
        };
        shows.then(|| format!("{root}{}", String::from_utf8_lossy(&p.as_bytes()[prefix.len()..])))
    };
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
                        // Not kept open between looks: an open handle keeps Windows from ejecting a USB disk.
                        j.release();
                        sleep_unless_stopped(&eng, Duration::from_millis(250));
                        continue;
                    }
                    let mut paths = |ids: &[u64]| ids.iter().filter_map(|&f| j.folder_path(f)).filter_map(|p| under(&p)).collect::<Vec<_>>();
                    let (folders, fresh) = (paths(&b.dirty_folders), paths(&b.fresh));
                    usn = b.next_usn;
                    eng.send(Job::Dirty { root: root.clone(), folders, fresh, position: Some((volume.clone(), usn)) });
                }
                Err(JournalError::Lost) => {
                    eng.send(Job::Rescan(root.clone()));
                    break; // reopen and start from the journal's current end
                }
                Err(e) => {
                    // A drive that went away: when it is back, its journal goes on from here.
                    win::log(&format!("{root}: journal read failed: {e:?}"));
                    start = Some((id, usn));
                    sleep_unless_stopped(&eng, Duration::from_secs(5));
                    break;
                }
            }
        }
    }
}

fn watch_tree(eng: Arc<Engine>, root: String) {
    win::background_thread();
    // Watching stopped for a while (an offline share, no access): what changed meanwhile isn't known.
    let gap = std::cell::Cell::new(false);
    while !eng.stop.load(Ordering::Relaxed) {
        let ok = watch::watch(&root, &eng.stop, &|c| match c {
            watch::Change::Started => {
                if gap.take() {
                    eng.send(Job::Rescan(root.clone()));
                }
            }
            watch::Change::Folders(folders, fresh) => eng.send(Job::Dirty { root: root.clone(), folders, fresh, position: None }),
            watch::Change::Overflow => eng.send(Job::Rescan(root.clone())),
        });
        if !ok {
            gap.set(true);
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

/// Whether a listing says anything new about an entry (dates to the second, as the index keeps them).
fn meta_differs(old: &Meta, new: &Meta) -> bool {
    let dir = new.attr & ATTR_DIR != 0;
    secs(old.mtime) != secs(new.mtime) || old.attr != new.attr || secs(old.ctime) != secs(new.ctime) || (!dir && old.size != new.size)
}

/// A new item of a listed folder: its name and details, what is in it (a folder's tree), or that tree built apart.
type Added = (Vec<u8>, Meta, Option<Tree>, Option<Index>);

/// Is `path` one of these (lowercase) folders, or in one?
fn covered(path: &str, folders: &HashSet<String>) -> bool {
    let p = path.trim_end_matches('\\').to_lowercase();
    !folders.is_empty() && (folders.contains(&p) || p.match_indices('\\').any(|(i, _)| folders.contains(&p[..i])))
}

/// Lists one folder again and brings the index in line with it. New subfolders are read whole, and so is one that took
/// the name of another (`fresh`: lowercase paths of folders renamed into their name since); those are added to
/// `walked`. False if stopped first.
fn rescan_folder(eng: &Engine, path: &str, exclude: &[String], fresh: &HashSet<String>, walked: &mut HashSet<String>) -> bool {
    // The nearest folder the index has, at or above `path`, and its root.
    let found = {
        let idx = eng.read();
        let mut p = path.trim_end_matches('\\');
        loop {
            if let Some(e) = idx.lookup(p).filter(|&e| idx.is_dir(e)) {
                break idx.root_of(e).cloned().map(|r| (e, p.to_string(), r));
            }
            match p.rfind('\\') {
                Some(i) => p = &p[..i],
                None => break None,
            }
        }
    };
    let Some((folder, fpath, root)) = found else { return true };
    let mut buf = Vec::new();
    let listing = match scan::list_dir(fpath.as_bytes(), &mut buf) {
        Ok(l) => l,
        Err(e) => {
            // Gone (its parent's change will also arrive), unless the whole drive is: then the files stay. Anything
            // else (access) leaves the index alone.
            let drive_there = || scan::stat(format!("{}\\", root.path).as_bytes()).is_some();
            if matches!(e.raw_os_error(), Some(2 | 3)) && folder != root.entry && drive_there() {
                eng.write().kill(folder);
            }
            return true;
        }
    };
    let existing: Vec<(Vec<u8>, u32, Meta)> = {
        let idx = eng.read();
        idx.children(folder).map(|c| (idx.name(c).to_vec(), c, idx.meta(c))).collect()
    };
    let mut by_name: HashMap<&[u8], (u32, Meta)> = HashMap::with_capacity(existing.len());
    let mut kills = Vec::new();
    for (n, c, m) in &existing {
        // (Two of one name: a file replaced while the MFT was read was seen both times.)
        if let Some((twin, _)) = by_name.insert(n, (*c, *m)) {
            kills.push(twin);
        }
    }
    // On a drive's own root, the pool parts show through their pool. (One in the index from before goes, as it is
    // left in `by_name`.)
    let pool_parts_hidden = folder == root.entry && !root.pool && root.path.len() == 2;
    let mut updates = Vec::new();
    let mut adds: Vec<(Vec<u8>, Meta, Option<Tree>)> = Vec::new();
    for it in &listing.items {
        let name = listing.name(it);
        let dir = it.meta.attr & ATTR_DIR != 0;
        if pool_parts_hidden && dir && scan::is_pool_part(name) {
            continue;
        }
        let mut child = fpath.as_bytes().to_vec();
        child.push(b'\\');
        child.extend_from_slice(name);
        if let Some((id, old)) = by_name.remove(name) {
            let replaced = dir && !fresh.is_empty() && fresh.contains(&wtf8_lossy(&child).to_lowercase());
            if (old.attr & ATTR_DIR != 0) == dir && !replaced {
                if meta_differs(&old, &it.meta) {
                    updates.push((id, it.meta));
                }
                continue;
            }
            kills.push(id);
        }
        if dir && is_excluded(exclude, &child) {
            continue;
        }
        let tree = scan::descend(it).then(|| {
            walked.insert(wtf8_lossy(&child).to_lowercase());
            let skip = |p: &[u8]| is_excluded(exclude, p);
            scan::walk(&child, 2, &eng.stop, &AtomicU64::new(0), &skip)
        });
        adds.push((name.to_vec(), it.meta, tree));
    }
    kills.extend(by_name.values().map(|(id, _)| *id));
    let own = scan::stat(fpath.as_bytes());
    if eng.stop.load(Ordering::Relaxed) {
        return false; // a tree read in part must not go in as a whole one
    }
    if kills.is_empty() && updates.is_empty() && adds.is_empty() && own.is_none() {
        return true;
    }
    // Big new trees are built apart, so that searches wait for one copy of each, not for every entry.
    let adds: Vec<Added> = adds
        .into_iter()
        .map(|(name, meta, tree)| match tree {
            Some(t) if t.entries > 20_000 => {
                let mut part = Index::new();
                let top = part.push_raw(NONE, &name, meta);
                part.roots.push(Root { entry: top, ..Default::default() });
                scan::add_tree(&mut part, top, &t);
                (name, meta, None, Some(part))
            }
            tree => (name, meta, tree, None),
        })
        .collect();
    let mut idx = eng.write();
    if !idx.is_alive(folder) {
        return true;
    }
    idx.kill_all(&kills);
    for (id, m) in updates {
        idx.set_meta(id, m);
    }
    for (name, meta, tree, part) in adds {
        if let Some(part) = part {
            idx.graft(folder, part);
            continue;
        }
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
    true
}

/// The orders that are saved, and carried over by a compaction, if they are current. (The other two come with the
/// layout: see [`Index`].)
const KEPT: [sort::SortKey; 2] = [sort::SortKey::Size, sort::SortKey::Mtime];

/// Keeps the presorted orders current: folds what changed into them (one pass each, no full sort), or builds an
/// order that doesn't exist yet. Those in `force`, and those searched with in the last ten minutes: an unused order
/// just collects marks, which a search sorts in (and the next fold clears).
fn maintain_orders(eng: &Engine, force: &[sort::SortKey], stale_for_long: bool) {
    // (key, wanted now: someone searched with it in the last ten seconds)
    let keys: Vec<(sort::SortKey, bool)> = {
        let used = eng.used.lock().unwrap_or_else(|p| p.into_inner());
        let ago = |k| if force.contains(k) { Some(Duration::ZERO) } else { used.get(k).map(Instant::elapsed) };
        sort::PRESORTED.iter().filter_map(|k| Some((*k, ago(k).filter(|t| t.as_secs() < 600)?.as_secs() < 10))).collect()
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
                    b if !active && b < 5000 && !stale_for_long => {}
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
    maintain_orders(eng, &KEPT, true);
    let idx = eng.index.read().unwrap_or_else(|p| p.into_inner());
    let t = Instant::now();
    match store::save(&idx, &eng.db) {
        Ok(()) => win::log(&format!("saved the index ({} entries) in {:.1?}; {} MB", idx.live, t.elapsed(), win::private_mb())),
        Err(e) => win::log(&format!("saving the index failed: {e}")),
    }
    idx.changes
}

/// Lays the index out anew once a tenth of it is dead (a drive read again leaves its old copy) or a twentieth is new:
/// both cost memory and time in every search until then.
fn tidy(eng: &Engine) {
    if !eng.read().wasteful() {
        return;
    }
    let t = Instant::now();
    maintain_orders(eng, &KEPT, true); // clean orders are carried over, any other would be built again
    let new = win::background_pool().install(|| eng.read().compacted());
    let old = std::mem::replace(&mut *eng.write(), new);
    let (dead, new) = (old.len() - old.live, old.len() - old.names.base());
    win::log(&format!("laid the index out anew in {:.1?}: {dead} dead entries dropped, {new} new ones taken in; {} MB", t.elapsed(), win::private_mb()));
    drop(old);
    (eng.notify)();
}

/// How often a root that couldn't be read is tried again.
const RETRY: Duration = Duration::from_secs(300);

/// How often the index may be laid out anew, and is saved while running if the drives can't be read again in seconds.
/// If they can (the service is there), once a day is enough: it is also saved at every exit and when Windows shuts
/// down, and hundreds of megabytes every two hours wear out a disk for nothing.
const LOOK: Duration = Duration::from_secs(2 * 3600);
const DAY: Duration = Duration::from_secs(24 * 3600);

/// Changes waiting to be looked at: folders to list again, folders that took their name from another (lowercase), and
/// how far each journal (root, volume) has been read once those have been.
#[derive(Default)]
struct Waiting {
    folders: BTreeSet<String>,
    fresh: HashSet<String>,
    positions: HashMap<(String, String), i64>,
}

impl Waiting {
    fn add(&mut self, other: Waiting) {
        self.folders.extend(other.folders);
        self.fresh.extend(other.fresh);
        for (k, usn) in other.positions {
            let p = self.positions.entry(k).or_insert(usn);
            *p = (*p).max(usn);
        }
    }
}

/// The updater thread's state: what is read and watched, and what waits.
struct Updater {
    eng: Arc<Engine>,
    opts: Options,
    plans: Vec<Plan>,
    /// Roots planned since the start (one without a journal is read at every start).
    seen: BTreeSet<String>,
    /// Journals followed (root, volume); an empty volume: the root's folder tree is watched.
    watching: HashSet<(String, String)>,
    /// Roots being read. What changes under them waits in `held`: their old copy, or none, is about to go.
    running: BTreeSet<String>,
    held: HashMap<String, Waiting>,
    /// Roots to read once more when the read under way is in (some of their changes weren't seen meanwhile).
    again: BTreeSet<String>,
    retry: HashMap<String, Instant>,
    waiting: Waiting,
    first_waiting: Option<Instant>,
    last_event: Instant,
    /// The volumes at the last look, and when to plan again after they changed.
    mounted: Vec<(String, Vec<String>)>,
    replan: Vec<Instant>,
}

impl Updater {
    /// Reads roots the index doesn't have (or has from a journal that can't bring it up to date) and watches each.
    fn start_plans(&mut self) {
        let pools = self.plans.iter().filter(|p| p.pool()).cloned().collect();
        self.eng.set_status(|s| s.pools = pools);
        for p in self.plans.clone() {
            let first = self.seen.insert(p.path.clone());
            let saved = self.eng.read().roots.iter().find(|r| r.path.eq_ignore_ascii_case(&p.path)).cloned();
            let current = saved.as_ref().is_some_and(|r| {
                let missing: Vec<&(String, String)> =
                    p.sources.iter().filter(|(v, px)| !r.sources.iter().any(|s| s.volume == *v && s.prefix == *px)).collect();
                // A journal that isn't there any more: another drive at this letter, a disk taken out of a pool.
                let other = r.sources.len() + missing.len() != p.sources.len();
                // Without a journal, what changed while SearchForm was closed left no trace: read once per start.
                let untraced = p.sources.is_empty() || (!missing.is_empty() && missing.iter().all(|(v, _)| Journal::open(v).is_err()));
                // A journal that was made anew or no longer reaches back to where the index stopped. Seen here, a pool
                // is read once; its watchers would each ask for it.
                let lost = |s: &Source| Journal::open(&s.volume).is_ok_and(|j| j.id != s.journal_id || j.first_usn > s.next_usn);
                !other && if untraced { !first } else { missing.is_empty() && !(first && r.sources.iter().any(lost)) }
            });
            if current {
                self.watch_root(&p, &saved.unwrap_or_default().sources);
            } else {
                // Watched from before it is read, so nothing that happens meanwhile goes unseen.
                let from = journal_positions(&p);
                self.watch_root(&p, &from);
                self.read_root(&p, Some(from));
            }
        }
    }

    /// Follows the journals of a root that aren't yet, from `from` (or from now).
    fn watch_root(&mut self, p: &Plan, from: &[Source]) {
        if p.sources.is_empty() && self.watching.insert((p.path.clone(), String::new())) {
            let (eng, root) = (self.eng.clone(), p.path.clone());
            std::thread::spawn(move || watch_tree(eng, root));
        }
        for (vol, prefix) in &p.sources {
            if !self.watching.insert((p.path.clone(), vol.clone())) {
                continue;
            }
            let saved = from.iter().find(|s| s.volume == *vol && s.prefix == *prefix).map(|s| (s.journal_id, s.next_usn));
            let start = saved.or_else(|| Journal::open(vol).ok().map(|j| (j.id, j.next_usn)));
            let (eng, root, vol, prefix) = (self.eng.clone(), p.path.clone(), vol.clone(), prefix.clone());
            std::thread::Builder::new()
                .name(format!("journal {}", p.path))
                .spawn(move || watch_journal(eng, root, vol, prefix, start))
                .ok();
        }
    }

    /// Reads a root in a thread of its own; false if one does already.
    fn read_root(&mut self, p: &Plan, from: Option<Vec<Source>>) -> bool {
        if !self.running.insert(p.path.clone()) {
            return false;
        }
        self.retry.remove(&p.path);
        let (eng, p, exclude) = (self.eng.clone(), p.clone(), self.opts.exclude.clone());
        std::thread::spawn(move || index_root(eng, p, exclude, from));
        true
    }

    fn on_dirty(&mut self, root: String, folders: Vec<String>, fresh: Vec<String>, position: Option<(String, i64)>) {
        let to = if self.running.contains(&root) { self.held.entry(root.clone()).or_default() } else { &mut self.waiting };
        to.folders.extend(folders);
        to.fresh.extend(fresh.iter().map(|f| f.to_lowercase()));
        if let Some((vol, usn)) = position {
            to.positions.insert((root, vol), usn);
        }
        self.first_waiting.get_or_insert_with(Instant::now);
        self.last_event = Instant::now();
    }

    fn on_indexed(&mut self, plan: Plan, tree: Tree, sources: Vec<Source>, method: Method, partial: bool) {
        let path = plan.path.clone();
        self.running.remove(&path);
        let held = self.held.remove(&path).unwrap_or_default();
        self.eng.progress.lock().unwrap_or_else(|p| p.into_inner()).remove(&path);
        if !self.plans.iter().any(|p| p.path == path) {
            self.again.remove(&path); // left out in the options while it was read
            return;
        }
        let known = self.eng.read().roots.iter().any(|r| r.path.eq_ignore_ascii_case(&path));
        if partial {
            // An offline share, no access, or a pool without one of its disks.
            win::log(&format!("{path} couldn't be read{}; trying again in {} minutes", if tree.unread() { "" } else { " whole" }, RETRY.as_secs() / 60));
            self.retry.insert(path.clone(), Instant::now() + RETRY);
        }
        if !partial || (!known && !tree.unread()) {
            // Part of a pool is better than none, but without journal positions: it is read again at the next start.
            self.install(plan, tree, if partial { Vec::new() } else { sources });
            // Only the orders in use: once the last root is in, the index is laid out anew, which orders it.
            maintain_orders(&self.eng, &[], true);
        }
        self.eng.set_status(|s| {
            s.unread.retain(|r| *r != path);
            s.methods.retain(|m| m.0 != path);
            if partial {
                s.unread.push(path.clone());
            } else {
                s.methods.push((path.clone(), method));
            }
        });
        // Now what changed while it was read.
        self.waiting.add(held);
        self.first_waiting.get_or_insert_with(Instant::now);
        if self.again.remove(&path) {
            self.on_rescan(&path);
        }
    }

    /// Puts a root that was read in the index, in place of its old copy. It is built apart, so that searches wait
    /// for one copy, not for millions of additions.
    fn install(&self, plan: Plan, tree: Tree, sources: Vec<Source>) {
        let meta = scan::stat(format!("{}\\", plan.path).as_bytes()).unwrap_or_default();
        let mut part = Index::new();
        let top = part.add_root(&plan.path, meta);
        scan::add_tree(&mut part, top, &tree);
        drop(tree);
        let out = excluded_entries(&part, self.opts.exclude.iter());
        part.kill_all(&out);
        let root = part.roots.last_mut().unwrap();
        root.sources = sources;
        root.pool = plan.pool();
        let old = self.copies(|r| r.path.eq_ignore_ascii_case(&plan.path));
        let mut idx = self.eng.write();
        for (path, below) in &old {
            idx.roots.retain(|r| r.path != *path);
            idx.bury(below);
        }
        idx.append(part);
    }

    /// Roots the index has and their entries, found under the read lock (they change only in this thread).
    fn copies(&self, of: impl Fn(&Root) -> bool) -> Vec<(String, Vec<u32>)> {
        let idx = self.eng.read();
        idx.roots.iter().filter(|r| of(r)).map(|r| (r.path.clone(), idx.below(r.entry))).collect()
    }

    fn on_rescan(&mut self, root: &str) {
        // A pool may have got a disk since it was planned.
        self.plans = plan(&self.opts);
        let Some(p) = self.plans.iter().find(|p| p.path.eq_ignore_ascii_case(root)).cloned() else { return };
        self.watch_root(&p, &[]);
        if !self.read_root(&p, None) {
            self.again.insert(p.path);
        }
    }

    fn on_reconfigure(&mut self, new: Options) {
        let old = std::mem::replace(&mut self.opts, new);
        self.plans = plan(&self.opts);
        self.prune();
        // Folders excluded from now on go; those no longer excluded are read with the folder above them.
        let out = excluded_entries(&self.eng.read(), self.opts.exclude.iter().filter(|x| !old.exclude.contains(x)));
        if !out.is_empty() {
            self.eng.write().kill_all(&out);
        }
        let back: Vec<&String> = old.exclude.iter().filter(|x| !self.opts.exclude.contains(x)).collect();
        for i in back.iter().filter_map(|x| Some((x, x.trim_end_matches('\\').rfind('\\')?))) {
            self.waiting.folders.insert(i.0[..i.1].to_string());
            self.first_waiting.get_or_insert_with(Instant::now);
        }
        self.start_plans();
        if back.iter().any(|x| folder_name(x).is_some()) {
            // They can be anywhere.
            for p in self.plans.clone() {
                self.on_rescan(&p.path);
            }
        }
    }

    /// Takes roots out of the index that aren't asked for. A drive that isn't there now (or is locked) keeps its
    /// files, as in Everything.
    fn prune(&mut self) {
        let skipped = |l: &str| self.opts.skip.iter().any(|s| s.trim_end_matches('\\').eq_ignore_ascii_case(l));
        let away = |r: &Root| r.path.len() == 2 && r.path.ends_with(':') && !skipped(&r.path) && !volumes::readable(&r.path);
        let gone = self.copies(|r| !self.plans.iter().any(|p| p.path.eq_ignore_ascii_case(&r.path)) && !away(r));
        if gone.is_empty() {
            return;
        }
        let mut idx = self.eng.write();
        for (path, below) in &gone {
            win::log(&format!("{path} isn't indexed any more"));
            idx.roots.retain(|r| r.path != *path);
            idx.bury(below);
        }
    }

    /// Plans again when a drive came or went (and twice more after: a new disk joins its pool a little later).
    fn look_at_drives(&mut self) {
        let now = volumes::mounted();
        if now != self.mounted {
            self.mounted = now;
            let t = Instant::now();
            self.replan = vec![t, t + Duration::from_secs(120), t + Duration::from_secs(1200)];
        }
        let due = |t: &Instant| *t <= Instant::now();
        if self.replan.iter().any(due) {
            self.replan.retain(|t| !due(t));
            self.plans = plan(&self.opts);
            self.start_plans();
            (self.eng.notify)();
        }
    }

    fn retry_unread(&mut self) {
        let due: Vec<String> = self.retry.iter().filter(|(_, t)| **t <= Instant::now()).map(|(p, _)| p.clone()).collect();
        for path in due {
            self.retry.remove(&path);
            if let Some(p) = self.plans.iter().find(|p| p.path == path).cloned() {
                self.read_root(&p, None);
            }
        }
    }

    fn apply_waiting(&mut self) {
        let w = std::mem::take(&mut self.waiting);
        self.first_waiting = None;
        if std::env::var_os("SEARCHFORM_TRACE_MEM").is_some() {
            win::log(&format!("rescanning {} folders; {} MB", w.folders.len(), win::private_mb()));
        }
        // Parents sort before their children, so a new folder is read whole once, by its parent's listing: what else
        // changed in it before now is in the index with that.
        let mut walked = HashSet::new();
        for f in &w.folders {
            if is_excluded(&self.opts.exclude, f.as_bytes()) || covered(f, &walked) {
                continue;
            }
            if !rescan_folder(&self.eng, f, &self.opts.exclude, &w.fresh, &mut walked) {
                return; // stopping: the journal positions stay, so the next start looks at these folders again
            }
        }
        // The index is now current up to these journal positions.
        let mut idx = self.eng.write();
        for ((root, vol), usn) in w.positions {
            if let Some(r) = idx.roots.iter_mut().find(|r| r.path.eq_ignore_ascii_case(&root)) {
                if let Some(s) = r.sources.iter_mut().find(|s| s.volume == vol) {
                    s.next_usn = s.next_usn.max(usn);
                }
            }
        }
    }
}

fn updater(eng: Arc<Engine>, rx: Receiver<Job>, opts: Options) {
    // The saved index is searched as it is: if it is due to be laid out anew, that comes a minute later. Only one
    // without its orders (saved before its drives were all read) isn't ready like that.
    let t = Instant::now();
    match store::load(&eng.db) {
        Ok(mut idx) => {
            let missing = |idx: &Index| -> Vec<sort::SortKey> { sort::PRESORTED.iter().copied().filter(|k| idx.sorts.get(*k).is_none()).collect() };
            if !missing(&idx).is_empty() && idx.wasteful() {
                idx.compact();
            }
            let missing = missing(&idx);
            if !missing.is_empty() {
                let built = win::background_pool().install(|| sort::build(&idx, &missing));
                idx.sorts.install(built);
            }
            idx.epoch += 1;
            win::log(&format!("loaded the index ({} entries) in {:.1?}; {} MB", idx.live, t.elapsed(), win::private_mb()));
            *eng.write() = idx;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => win::log(&format!("the saved index can't be used ({e}); indexing again")),
    }
    eng.set_status(|s| s.loaded = true);
    win::log(&format!("ready: {} MB", win::private_mb()));

    let mut u = Updater {
        plans: plan(&opts),
        opts,
        eng: eng.clone(),
        seen: BTreeSet::new(),
        watching: HashSet::new(),
        running: BTreeSet::new(),
        held: HashMap::new(),
        again: BTreeSet::new(),
        retry: HashMap::new(),
        waiting: Waiting::default(),
        first_waiting: None,
        last_event: Instant::now(),
        mounted: volumes::mounted(),
        replan: Vec::new(),
    };
    u.prune();
    u.start_plans();

    let mut saved_changes = eng.read().changes;
    let mut last_save = Instant::now();
    let mut last_orders = Instant::now();
    let mut last_fold = Instant::now();
    let mut last_look = Instant::now();
    let mut next_tidy = Instant::now() + Duration::from_secs(60);
    loop {
        let stopping = eng.stop.load(Ordering::Relaxed);
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Job::Dirty { root, folders, fresh, position }) => u.on_dirty(root, folders, fresh, position),
            Ok(Job::Indexed { plan, tree, sources, method, partial }) if !stopping => {
                u.on_indexed(plan, tree, sources, method, partial);
                (eng.notify)();
                if u.running.is_empty() {
                    tidy(&eng);
                    saved_changes = save(&eng);
                    last_save = Instant::now();
                }
            }
            Ok(Job::Indexed { .. }) => {}
            Ok(Job::Rescan(root)) => u.on_rescan(&root),
            Ok(Job::Reconfigure(new)) => {
                u.on_reconfigure(new);
                (eng.notify)();
            }
            Ok(Job::Save) => {
                saved_changes = save(&eng);
                last_save = Instant::now();
            }
            // Changes still waiting are in the journals after the saved positions: the next start reads them.
            Ok(Job::Quit) | Err(RecvTimeoutError::Disconnected) => {
                eng.stop.store(true, Ordering::Relaxed);
                win::foreground_thread(); // Setup, or Windows shutting down, waits for this
                if eng.read().changes != saved_changes {
                    save(&eng);
                }
                return;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        if stopping {
            continue; // Quit is on its way
        }
        // Changed folders: after a quiet moment, or every second while changes keep coming. When nobody has
        // searched for a minute, every five seconds: a folder that keeps changing is then listed once, not ten times.
        let idle = eng.used.lock().unwrap_or_else(|p| p.into_inner()).values().all(|t| t.elapsed() > Duration::from_secs(60));
        let (quiet, most) = if idle { (Duration::from_secs(2), Duration::from_secs(5)) } else { (Duration::from_millis(200), Duration::from_secs(1)) };
        if u.first_waiting.is_some_and(|first| u.last_event.elapsed() > quiet || first.elapsed() > most) {
            u.apply_waiting();
            (eng.notify)();
        }
        // Orders in use: folded when many changes wait, or every 30 seconds; looked at every two seconds.
        if last_orders.elapsed() > Duration::from_secs(2) {
            let long = last_fold.elapsed() > Duration::from_secs(30);
            maintain_orders(&eng, &[], long);
            if long {
                last_fold = Instant::now();
            }
            last_orders = Instant::now();
        }
        if last_look.elapsed() > Duration::from_secs(10) {
            last_look = Instant::now();
            u.look_at_drives();
            u.retry_unread();
        }
        if Instant::now() > next_tidy && u.running.is_empty() {
            next_tidy = Instant::now() + LOOK;
            tidy(&eng);
            let every = if mft::service_there() { DAY } else { LOOK };
            if last_save.elapsed() > every && eng.read().changes != saved_changes {
                saved_changes = save(&eng);
                last_save = Instant::now();
            }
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
        // By name, wherever it is.
        let ex = vec!["Node_Modules".to_string(), ".git".to_string()];
        assert!(is_excluded(&ex, br"D:\a\node_modules") && is_excluded(&ex, br"D:\a\node_modules\b\c.js") && is_excluded(&ex, br"C:\.git"));
        assert!(!is_excluded(&ex, br"D:\a\node_modules2\x") && !is_excluded(&ex, br"D:\a\.gitignore") && !is_excluded(&["".to_string()], b"C:"));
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
        // (The engine's threads run at the lowest disk priority: a busy PC can keep them waiting.)
        let wait = |eng: &Engine, text: &str, n: usize| {
            for _ in 0..600 {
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
        // A deep tree made at once is read once, not again for each folder in it.
        let mut deep = dir.join("deep");
        for level in 0..8 {
            deep.push(format!("level{level}"));
            std::fs::create_dir_all(&deep).unwrap();
            for i in 0..30 {
                std::fs::write(deep.join(format!("omega{i}.txt")), b"o").unwrap();
            }
        }
        assert!(wait(&eng, "omega", 240), "all of the deep tree");
        let (len, live) = (eng.read().len(), eng.read().live);
        assert!(len < live * 5 / 2, "{len} entries made for {live}");
        eng.shutdown();
        // A folder without a journal: what was made while SearchForm was closed shows after the next start.
        std::fs::write(dir.join("sub").join("gamma.txt"), b"g").unwrap();
        let eng = Engine::start(opts, db.clone(), Box::new(|| {}));
        assert!(wait(&eng, "beta", 1), "loaded from the saved index");
        assert!(wait(&eng, "gamma", 1), "read again at the start");
        eng.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&db);
    }

    /// Folders that trade names, exclusions changed while running, and a folder that can't be read.
    #[test]
    fn keeps_up_with_swaps_options_and_missing_folders() {
        let dir = std::env::temp_dir().join(format!("sf-engine2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (f, t) in [("site", "old1"), ("site-v2", "new1"), ("keep", "kept")] {
            std::fs::create_dir_all(dir.join(f)).unwrap();
            std::fs::write(dir.join(f).join(format!("{t}.html")), b"x").unwrap();
        }
        let missing = dir.with_extension("later");
        let db = dir.with_extension("db");
        let opts = Options {
            skip: ('A'..='Z').map(|c| format!("{c}:")).collect(),
            folders: vec![dir.to_string_lossy().into_owned(), missing.to_string_lossy().into_owned()],
            ..Default::default()
        };
        let paths = |eng: &Engine, text: &str| {
            let r = eng.search(&Query { text: text.into(), filter: String::new(), mods: Mods::default(), sort: sort::SortKey::Path, desc: false });
            let idx = eng.read();
            r.ids.iter().map(|e| idx.path(e)).collect::<Vec<_>>()
        };
        let wait = |eng: &Engine, what: &str, ok: &dyn Fn() -> bool| {
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(60) {
                if ok() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            panic!("{what}: {:?}", paths(eng, ".html"));
        };
        let eng = Engine::start(opts.clone(), db.clone(), Box::new(|| {}));
        wait(&eng, "indexed", &|| paths(&eng, "*.html").len() == 3);
        wait(&eng, "reported as not readable", &|| eng.status().unread.len() == 1);

        // site -> site-old, site-v2 -> site: the index has a `site` with the other files in it.
        std::fs::rename(dir.join("site"), dir.join("site-old")).unwrap();
        std::fs::rename(dir.join("site-v2"), dir.join("site")).unwrap();
        wait(&eng, "swapped", &|| paths(&eng, r"site\new1").len() == 1 && paths(&eng, r"site-old\old1").len() == 1 && paths(&eng, r"\site\old1").is_empty());

        // Excluding takes what is in the index out, and back in when it is allowed again.
        let out = Options { exclude: vec![dir.join("keep").to_string_lossy().into_owned()], ..opts.clone() };
        eng.reconfigure(out);
        wait(&eng, "excluded", &|| paths(&eng, "kept").is_empty() && paths(&eng, "*.html").len() == 2);
        eng.reconfigure(opts.clone());
        wait(&eng, "allowed again", &|| paths(&eng, "kept").len() == 1);

        // The same by name, which also keeps new ones of that name out.
        eng.reconfigure(Options { exclude: vec!["KEEP".into()], ..opts.clone() });
        wait(&eng, "excluded by name", &|| paths(&eng, "kept").is_empty() && paths(&eng, "*.html").len() == 2);
        std::fs::create_dir_all(dir.join("site").join("keep")).unwrap();
        std::fs::write(dir.join("site").join("keep").join("kept2.html"), b"x").unwrap();
        std::fs::write(dir.join("site").join("after.html"), b"x").unwrap();
        wait(&eng, "a new one", &|| paths(&eng, "after.html").len() == 1 && paths(&eng, "kept2").is_empty());
        eng.reconfigure(opts);
        wait(&eng, "allowed again by name", &|| paths(&eng, "kept").len() == 2);

        // The missing folder, once it is there.
        std::fs::create_dir_all(&missing).unwrap();
        std::fs::write(missing.join("late.html"), b"x").unwrap();
        eng.rescan(&missing.to_string_lossy());
        wait(&eng, "read once it was there", &|| paths(&eng, "late.html").len() == 1 && eng.status().unread.is_empty());
        eng.shutdown();
        for d in [&dir, &missing] {
            let _ = std::fs::remove_dir_all(d);
        }
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn folder_containment() {
        let walked = HashSet::from([r"d:\a\b".to_string()]);
        assert!(covered(r"D:\A\b", &walked) && covered(r"D:\a\B\c\d", &walked) && covered(r"D:\a\b\", &walked));
        assert!(!covered(r"D:\a", &walked) && !covered(r"D:\a\bc", &walked) && !covered(r"D:\a\b", &HashSet::new()));
        assert!(is_under(br"C:\Users\J", br"c:\users"));
        assert!(is_under(b"C:", b"c:"));
        assert!(!is_under(br"C:\Users2", br"C:\Users"));
        // (A byte compare: this must not be a slice into the middle of a character.)
        assert!(!is_under("C:\\J\u{fc}rgen\\x".as_bytes(), br"\\nas\media"));
    }
}
