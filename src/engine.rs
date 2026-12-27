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
use std::sync::{Arc, Condvar, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use crate::fs::journal::{Journal, JournalError, follow};
use crate::fs::scan::{self, Item, Listing, Tree};
use crate::fs::volumes::{self, DRIVE_FIXED, DRIVE_REMOVABLE, Member, Mounts};
use crate::fs::{mft, watch};
use crate::index::{ATTR_DIR, ATTR_REPARSE, Index, Meta, NONE, Root, Source, eq_fold, secs, sort, store, wtf8_lossy};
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

impl Options {
    /// Is the drive at this letter (`E:`) left out?
    fn skips(&self, letter: &str) -> bool {
        self.skip.iter().any(|s| s.trim_end_matches('\\').eq_ignore_ascii_case(letter))
    }

    /// Is a drive of this type at this letter to be indexed?
    fn wants(&self, letter: &str, drive_type: u32) -> bool {
        !self.skips(letter) && (drive_type == DRIVE_FIXED || (self.removable && drive_type == DRIVE_REMOVABLE))
    }
}

/// One root to index and how.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// `C:`, `D:`, `\\server\share`, `E:\Photos`
    pub path: String,
    pub label: String,
    /// `\\?\Volume{guid}\` of the drive at that letter; None for a folder added on its own.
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

    /// The journals to follow, or one without a name: the root's folder tree is watched instead.
    fn followed(&self) -> Vec<(String, String)> {
        if self.sources.is_empty() { vec![Default::default()] } else { self.sources.clone() }
    }

    /// Does this read the same disks (whatever they are called now)?
    fn same_drive(&self, other: &Plan) -> bool {
        self.volume == other.volume && self.sources == other.sources
    }
}

/// The roots `opts` asks for on this PC as it is now.
pub fn plan(opts: &Options) -> Vec<Plan> {
    let vols = volumes::volumes();
    let pools = volumes::pools(&vols);
    let mut out = Vec::new();
    for v in &vols {
        let Some(letter) = v.letter() else { continue };
        if !opts.wants(&letter, v.drive_type) || v.fs.is_empty() {
            continue;
        }
        if v.pool {
            let Some(p) = pools.iter().find(|p| p.letter == letter) else { continue };
            out.push(Plan {
                path: letter,
                label: v.label.clone(),
                volume: Some(v.guid.clone()),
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

/// Plans made `now`, and those of `before` for drives that are missing there but haven't `gone`.
fn with_busy(mut now: Vec<Plan>, before: &[Plan], gone: impl Fn(&Plan) -> bool) -> Vec<Plan> {
    let missing: Vec<&Plan> = before.iter().filter(|p| p.volume.is_some() && !now.iter().any(|n| n.path == p.path)).collect();
    now.extend(missing.into_iter().filter(|p| !gone(p)).cloned());
    now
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
    /// The window searches again by itself, because the index changed: that isn't someone searching (see [`Care`]).
    pub refresh: bool,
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
    /// The regular expressions among those that are about names.
    pub regexes: Vec<regex::bytes::Regex>,
    /// A function the search asks for that there isn't (`width:`): that term finds nothing.
    pub unknown: Option<String>,
    pub took: Duration,
    /// On how many threads.
    pub threads: usize,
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
    /// The updater ended after a panic: the index stays as it is, whatever changes, until SearchForm is started again.
    pub stopped: bool,
    /// Drives that are in the index but not there now, with how many files and folders it has of each
    /// ([`Engine::forget`] takes them out).
    pub away: Vec<(String, u64)>,
}

/// On which of its pool's disks a file or folder really is: the disk's label and the path there. (This asks the disks:
/// one that sleeps takes seconds to wake.)
pub fn disks_of(pool: &Plan, path: &str) -> Vec<(String, String)> {
    let rest = &path[pool.path.len()..];
    let there = pool.members.iter().map(|m| (m.label.clone(), format!("{}{rest}", m.path())));
    there.filter(|(_, p)| scan::stat(p.as_bytes()).is_some()).collect()
}

/// A stretch of a volume's change journal. What changed in it is in the folders reported with it.
#[derive(Clone, Debug, PartialEq)]
struct Span {
    volume: String,
    journal: u64,
    from: i64,
    to: i64,
}

impl Span {
    /// Once those folders have been looked at, the index is current up to the end of this stretch, unless something
    /// before it is missing: then its position stays, and the next start reads the journal from there again.
    fn advance(&self, s: &mut Source) {
        if s.volume == self.volume && s.journal_id == self.journal && self.from <= s.next_usn {
            s.next_usn = s.next_usn.max(self.to);
        }
    }
}

enum Job {
    /// Under `root`: folders to list again, folders renamed into their names, and the stretch of one of its journals
    /// that this is all of.
    Dirty { root: String, folders: Vec<String>, fresh: Vec<String>, read: Option<Span> },
    /// A root read whole; `partial`: it, or a pool's disk, couldn't be.
    Indexed { plan: Plan, tree: Tree, sources: Vec<Source>, method: Method, partial: bool },
    /// A root to read again. `missed`: because changes were missed until then, not because the user wants it.
    Rescan { root: String, missed: Option<Instant> },
    Forget(Vec<String>),
    Reconfigure(Options),
    /// Someone searches, after a while without: what waits is looked at now.
    Searched,
    Save,
    Quit,
}

/// Who would notice a change now: how soon it has to be in the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Care {
    /// Someone searched in the last minute.
    Searching,
    /// The window shows results, and refreshes them by itself.
    Showing,
    Nobody,
}

impl Care {
    /// With the last search, and the last refresh of the window, this long ago.
    fn of(searched: Option<Duration>, refreshed: Option<Duration>) -> Care {
        let lately = |t: Option<Duration>| t.is_some_and(|t| t <= Duration::from_secs(60));
        if lately(searched) {
            Care::Searching
        } else if lately(refreshed) {
            Care::Showing
        } else {
            Care::Nobody
        }
    }

    /// Changed folders are looked at after a quiet moment this long, or this long after the first change while more keep
    /// coming: a folder that keeps changing is then listed once, not ten times.
    fn batch(self) -> (Duration, Duration) {
        let (quiet, most) = match self {
            Care::Searching => (200, 1000),
            Care::Showing => (1000, 3000),
            Care::Nobody => (2000, 10_000),
        };
        (Duration::from_millis(quiet), Duration::from_millis(most))
    }

    /// How often the change journals are looked at.
    fn poll(self) -> Duration {
        Duration::from_millis(if self == Care::Searching { 250 } else { 1000 })
    }
}

/// When each order was last searched with.
#[derive(Default)]
struct Used {
    /// By someone.
    searched: HashMap<sort::SortKey, Instant>,
    /// By the window itself (see [`Query::refresh`]).
    refreshed: HashMap<sort::SortKey, Instant>,
}

impl Used {
    fn care(&self) -> Care {
        let last = |of: &HashMap<sort::SortKey, Instant>| of.values().max().map(Instant::elapsed);
        Care::of(last(&self.searched), last(&self.refreshed))
    }
}

/// What watchers wait at between two looks. It rings when they shouldn't wait any longer: someone searches, one is to end,
/// SearchForm closes.
#[derive(Default)]
struct Bell {
    rung: Mutex<u64>,
    wake: Condvar,
}

impl Bell {
    fn ring(&self) {
        *self.rung.lock().unwrap_or_else(|p| p.into_inner()) += 1;
        self.wake.notify_all();
    }

    /// How often it has rung. (Asked for before looking whether there is something to do: a ring since then counts.)
    fn heard(&self) -> u64 {
        *self.rung.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Waits this long, or until it rings after it was `heard` this often.
    fn wait(&self, d: Duration, heard: u64) {
        let rung = self.rung.lock().unwrap_or_else(|p| p.into_inner());
        drop(self.wake.wait_timeout_while(rung, d, |n| *n == heard));
    }
}

pub struct Engine {
    pub index: RwLock<Index>,
    /// What was searched with (the updater keeps those orders folded).
    used: Mutex<Used>,
    bell: Bell,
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
        let (eng, rx) = Engine::new(db, notify);
        let e2 = eng.clone();
        let h = std::thread::Builder::new()
            .name("updater".into())
            .spawn(move || {
                win::background_thread();
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| updater(e2.clone(), rx, opts))).is_err() {
                    // (Nothing is saved from here on: what it was doing may be done by half. Nobody needs to watch.)
                    win::log("the index updater stopped after a panic");
                    e2.stop.store(true, Ordering::Relaxed);
                    e2.bell.ring();
                    e2.progress.lock().unwrap_or_else(|p| p.into_inner()).clear();
                    e2.set_status(|s| s.stopped = true);
                }
            })
            .expect("updater thread");
        *eng.updater.lock().unwrap() = Some(h);
        eng
    }

    /// One without its updater, and what is sent to that.
    fn new(db: PathBuf, notify: Box<dyn Fn() + Send + Sync>) -> (Arc<Engine>, Receiver<Job>) {
        let (tx, rx) = channel();
        let eng = Arc::new(Engine {
            index: RwLock::new(Index::new()),
            used: Mutex::default(),
            bell: Bell::default(),
            status: Mutex::new(Status::default()),
            progress: Mutex::new(HashMap::new()),
            jobs: Mutex::new(tx),
            notify,
            stop: AtomicBool::new(false),
            db,
            updater: Mutex::new(None),
        });
        (eng, rx)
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
        self.bell.ring();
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
        self.send(Job::Rescan { root: root.to_string(), missed: None });
    }

    /// Takes drives that aren't there now (see [`Status::away`]) out of the index, for good. One that is there after all
    /// stays.
    pub fn forget(&self, roots: &[String]) {
        self.send(Job::Forget(roots.to_vec()));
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

    /// Up to where in this journal the index has the changes under `root`.
    fn position(&self, root: &str, (volume, prefix): &(String, String)) -> Option<(u64, i64)> {
        let idx = self.read();
        let r = idx.roots.iter().find(|r| r.path == root)?;
        r.sources.iter().find(|s| s.volume == *volume && s.prefix == *prefix).map(|s| (s.journal_id, s.next_usn))
    }

    fn care(&self) -> Care {
        self.used.lock().unwrap_or_else(|p| p.into_inner()).care()
    }

    fn set_status(&self, f: impl FnOnce(&mut Status)) {
        f(&mut self.status.lock().unwrap_or_else(|p| p.into_inner()));
        (self.notify)();
    }

    pub fn search(&self, q: &Query) -> Results {
        self.search_on(q, q.refresh)
    }

    /// [`Engine::search`] on all threads, or (`few`) on four: that costs less, but a search that then takes long keeps the
    /// index from being changed all the while, and with it every other search and the window from reading it.
    pub fn search_on(&self, q: &Query, few: bool) -> Results {
        let t = Instant::now();
        let before = {
            let mut used = self.used.lock().unwrap_or_else(|p| p.into_inner());
            let before = used.care();
            if q.refresh { &mut used.refreshed } else { &mut used.searched }.insert(q.sort, t);
            before
        };
        if before != Care::Searching && !q.refresh {
            // Whatever has changed meanwhile comes in now.
            self.bell.ring();
            self.send(Job::Searched);
        }
        let node = match (parse(&q.text, q.mods), parse(&q.filter, Mods::default())) {
            (Ok(n), Ok(f)) => crate::search::Node::and(vec![f, n]),
            (Err(e), _) | (_, Err(e)) => return Results { error: Some(e), took: t.elapsed(), ..Default::default() },
        };
        let find = || {
            let idx = self.read();
            let mut r = Results { epoch: idx.epoch, changes: idx.changes, ..Default::default() };
            match eval::run(&idx, &node) {
                Ok(hits) => {
                    r.ids = sort::ordered_for_search(&idx, &hits, q.sort, q.desc);
                    node.highlights(&mut r.highlights);
                    r.regexes = eval::regexes(&r.highlights);
                    r.unknown = node.unknown_function().map(String::from);
                }
                Err(e) => r.error = Some(e),
            }
            r
        };
        let mut r = if few { win::refresh_pool().install(find) } else { find() };
        (r.took, r.threads) = (t.elapsed(), if few { win::refresh_pool().current_num_threads() } else { rayon::current_num_threads() });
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

/// `E:`, not a folder added on its own.
fn is_letter(root: &str) -> bool {
    root.len() == 2 && root.ends_with(':')
}

/// Is `path` the folder `root` or something in it (without case)?
fn is_under(path: &[u8], root: &[u8]) -> bool {
    path.len() >= root.len() && path[..root.len()].eq_ignore_ascii_case(root) && (path.len() == root.len() || path[root.len()] == b'\\')
}

/// Reads one volume (or one folder on it, for a pool member): its MFT when it has one (`ntfs`) and it can be opened, else
/// folder by folder.
fn read_volume(volume: &str, part: Option<&str>, walk_path: &str, ntfs: bool, exclude: &[String], progress: &AtomicU64, stop: &AtomicBool) -> (Tree, Method) {
    // The MFT: directly when this process may open the volume (administrator), else through the service.
    let scan = || match mft::VolumeDevice::open(volume) {
        Ok(dev) => Some(win::background_pool().install(|| mft::read(&dev, &|n| progress.store(n, Ordering::Relaxed)))),
        Err(_) => match mft::read_via_service(volume) {
            Err(e) if e.raw_os_error() == Some(2) => None, // no service
            r => Some(r),
        },
    };
    if let Some(scan) = ntfs.then(scan).flatten() {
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

/// Is the drive or folder of a root there now, and is it still this volume?
fn there(root: &str, volume: Option<&str>) -> bool {
    scan::exists(format!("{root}\\").as_bytes()) && volume.is_none_or(|v| volumes::is_at(v, root))
}

/// What a volume says about its change journal.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Now {
    /// Its number, and which changes it still has.
    Active { id: u64, first: i64, next: i64 },
    /// It has none.
    Off,
    /// It can't be asked now (busy, locked).
    Unknown,
}

fn journal_now(volume: &str) -> Now {
    match Journal::open(volume) {
        Ok(j) => Now::Active { id: j.id, first: j.first_usn, next: j.next_usn },
        Err(JournalError::NotActive) => Now::Off,
        Err(_) => Now::Unknown,
    }
}

/// Can a journal no longer say what happened since the index stopped reading it? It was made anew, or has moved past that
/// point (or back behind it: a drive restored from an image), or it is gone.
fn lost(s: &Source, now: Now) -> bool {
    match now {
        Now::Active { id, first, next } => id != s.journal_id || !(first..=next).contains(&s.next_usn),
        Now::Off => true,
        Now::Unknown => false, // (its watcher finds out)
    }
}

/// Can the index go on with the copy it has of a root (`saved`), or does the root have to be read? `came`: it wasn't
/// there a moment ago (this is the first look since the start, it was away, or another drive was at its letter).
fn up_to_date(saved: Option<&Root>, p: &Plan, came: bool, journal: impl Fn(&str) -> Now) -> bool {
    let Some(r) = saved else { return false };
    let same = |s: &Source, (volume, prefix): &(String, String)| s.volume == *volume && s.prefix == *prefix;
    // The copy is of another drive, or of a pool with a disk that isn't in it any more.
    if r.sources.iter().any(|s| !p.sources.iter().any(|x| same(s, x))) {
        return false;
    }
    let unread: Vec<&(String, String)> = p.sources.iter().filter(|x| !r.sources.iter().any(|s| same(s, x))).collect();
    if p.sources.is_empty() || !unread.is_empty() {
        // Without a journal, what changed while nobody watched left no trace: read whenever it comes. With one that the
        // copy knows nothing of (a new disk in a pool), read now.
        return !came && !unread.iter().any(|(v, _)| matches!(journal(v), Now::Active { .. }));
    }
    // Seen here, a pool is read once; its watchers would each ask for it.
    !came || !r.sources.iter().any(|s| lost(s, journal(&s.volume)))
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
                        let (mut t, method) = read_volume(&m.volume, Some(&m.part), &m.path(), true, &[], progress, stop);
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
        let partial = parts.iter().any(|p| p.0.unread() || p.0.cut);
        (scan::merge(parts.into_iter().map(|p| p.0).collect()), method, partial)
    } else {
        let (tree, method) = if let Some(vol) = &plan.volume {
            read_volume(vol, None, &plan.path, !plan.sources.is_empty(), &exclude, &progress, &eng.stop)
        } else {
            let skip = |p: &[u8]| is_excluded(&exclude, p);
            (scan::walk(plan.path.as_bytes(), 4, &eng.stop, &progress, &skip), Method::Folders)
        };
        // (Gone, or another drive at its letter: what was read isn't all of this one, or not of this one.)
        let partial = tree.unread() || tree.cut || !there(&plan.path, plan.volume.as_deref());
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

/// Runs the reading of a root. If that panics (the log says why), the root is one that couldn't be read: tried again later,
/// and what changes under it doesn't wait for ever.
fn or_unread(eng: &Engine, plan: Plan, read: impl FnOnce()) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)).is_err() {
        eng.send(Job::Indexed { plan, tree: Tree { failed: 1, ..Default::default() }, sources: Vec::new(), method: Method::Folders, partial: true });
    }
}

/// Runs a watcher, and again if it panics (the log says why): `watch` is told whether it did, and so missed something.
fn keep_watching(eng: &Engine, ended: &AtomicBool, watch: impl Fn(bool)) {
    let mut again = false;
    loop {
        let heard = eng.bell.heard();
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| watch(again))).is_ok() || ended.load(Ordering::Relaxed) {
            return;
        }
        again = true;
        eng.bell.wait(Duration::from_secs(60), heard);
    }
}

/// Follows one journal from `start` (else from its end) and reports what changed under `root`, until `ended`. `missed`:
/// changes were, so the root has to be read again. That is asked for once the journal is followed from a known place:
/// what happened between the two would be in neither.
fn watch_journal(eng: Arc<Engine>, root: String, (volume, prefix): (String, String), start: Option<(u64, i64)>, missed: bool, ended: Arc<AtomicBool>) {
    win::background_thread();
    let over = || eng.stop.load(Ordering::Relaxed) || ended.load(Ordering::Relaxed);
    let (mut start, mut missed) = (start, missed);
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
    let shown = |paths: Vec<String>| paths.iter().filter_map(|p| under(p)).collect::<Vec<_>>();
    let mut said = false; // (a locked drive stays closed for hours)
    loop {
        let heard = eng.bell.heard();
        if over() {
            return;
        }
        let mut j = match Journal::open(&volume) {
            Ok(j) => j,
            Err(JournalError::NotActive) => {
                win::log(&format!("{root} no change journal on {volume}; watching the folder tree instead"));
                return watch_tree(eng, root, ended, missed || start.is_some());
            }
            Err(e) => {
                if !std::mem::replace(&mut said, true) {
                    win::log(&format!("{root} can't open the journal of {volume}: {e:?}"));
                }
                missed |= start.is_none(); // (nothing says what happened until it can be opened)
                eng.bell.wait(Duration::from_secs(30), heard);
                continue;
            }
        };
        said = false;
        let (id, mut usn) = match start.take() {
            Some((id, usn)) if id == j.id && (j.first_usn..=j.next_usn).contains(&usn) => (id, usn),
            s => {
                missed |= s.is_some();
                (j.id, j.next_usn)
            }
        };
        if std::mem::take(&mut missed) {
            eng.send(Job::Rescan { root: root.clone(), missed: Some(Instant::now()) });
        }
        loop {
            let heard = eng.bell.heard();
            if over() {
                return;
            }
            let looked = follow(&mut j, &mut usn, Duration::from_millis(250), &over, &mut |folders, fresh, read| {
                let read = read.map(|(from, to)| Span { volume: volume.clone(), journal: id, from, to });
                eng.send(Job::Dirty { root: root.clone(), folders: shown(folders), fresh: shown(fresh), read });
            });
            match looked {
                Ok(()) => {
                    // Not kept open between looks: an open handle keeps Windows from ejecting a USB disk.
                    j.release();
                    eng.bell.wait(eng.care().poll(), heard);
                }
                Err(JournalError::Lost) => {
                    missed = true;
                    break; // reopen and start from the journal's current end
                }
                Err(e) => {
                    // A drive that went away: when it is back, its journal goes on from here.
                    win::log(&format!("{root} journal read failed: {e:?}"));
                    start = Some((id, usn));
                    eng.bell.wait(Duration::from_secs(5), heard);
                    break;
                }
            }
        }
    }
}

/// Watches a root's folder tree, until `ended`. `gap`: something was missed before.
fn watch_tree(eng: Arc<Engine>, root: String, ended: Arc<AtomicBool>, gap: bool) {
    win::background_thread();
    let over = || eng.stop.load(Ordering::Relaxed) || ended.load(Ordering::Relaxed);
    // Watching stopped for a while (an offline share, no access): what changed meanwhile isn't known.
    let gap = std::cell::Cell::new(gap);
    let missed = || eng.send(Job::Rescan { root: root.clone(), missed: Some(Instant::now()) });
    loop {
        let heard = eng.bell.heard();
        if over() {
            return;
        }
        let ok = watch::watch(&root, &over, &|c| match c {
            watch::Change::Started if gap.take() => missed(),
            watch::Change::Started => {}
            watch::Change::Folders(folders, fresh) => eng.send(Job::Dirty { root: root.clone(), folders, fresh, read: None }),
            watch::Change::Overflow => missed(),
        });
        if !ok {
            gap.set(true);
            eng.bell.wait(Duration::from_secs(30), heard);
        }
    }
}

/// Whether a listing says anything new about an entry (dates to the second, as the index keeps them).
fn meta_differs(old: &Meta, new: &Meta) -> bool {
    let dir = new.attr & ATTR_DIR != 0;
    secs(old.mtime) != secs(new.mtime) || old.attr != new.attr || secs(old.ctime) != secs(new.ctime) || (!dir && old.size != new.size)
}

/// What a listing of a folder says is different from what the index has in it.
#[derive(Debug, Default, PartialEq)]
struct Different {
    /// Entries that are gone.
    gone: Vec<u32>,
    changed: Vec<(u32, Meta)>,
    /// Items (their places in the listing) that are new.
    new: Vec<usize>,
}

/// Compares folder `folder` of the index with a listing of it, but for the items to `skip`, which aren't shown there. `other`:
/// is a folder another one than that of its name in the index?
fn compare(idx: &Index, folder: u32, l: &Listing, skip: impl Fn(&Item) -> bool, other: impl Fn(&Item) -> bool) -> Different {
    let mut done: Vec<bool> = l.items.iter().map(skip).collect();
    let mut by_name: Option<HashMap<&[u8], usize>> = None;
    let (mut d, mut next) = (Different::default(), 0);
    for e in idx.children(folder) {
        let name = idx.name(e);
        // Both are in much the same order: mostly it is the next one.
        let at = match l.items.get(next).filter(|it| l.name(it) == name) {
            Some(_) => Some(next),
            None => by_name.get_or_insert_with(|| l.items.iter().enumerate().map(|(i, it)| (l.name(it), i)).collect()).get(name).copied(),
        };
        // (Done already: two entries of one name. A file replaced while the MFT was read was seen both times.)
        let Some(i) = at.filter(|&i| !done[i]) else {
            d.gone.push(e);
            continue;
        };
        next = i + 1;
        let it = &l.items[i];
        let dir = it.meta.attr & ATTR_DIR != 0;
        if idx.is_dir(e) != dir || (dir && other(it)) {
            d.gone.push(e); // the item is new
            continue;
        }
        done[i] = true;
        if meta_differs(&idx.meta(e), &it.meta) {
            d.changed.push((e, it.meta));
        }
    }
    d.new = (0..done.len()).filter(|&i| !done[i]).collect();
    d
}

/// A new item of a listed folder: its name and details, what is in it (a folder's tree), or that tree built apart.
type Added = (Vec<u8>, Meta, Option<Tree>, Option<Index>);

/// Is `path` one of these (lowercase) folders, or in one?
fn covered(path: &str, folders: &HashSet<String>) -> bool {
    if folders.is_empty() {
        return false;
    }
    let p = path.trim_end_matches('\\').to_lowercase();
    folders.contains(&p) || p.match_indices('\\').any(|(i, _)| folders.contains(&p[..i]))
}

/// The folders found in the index while a batch of changes is looked at: hundreds of changed folders can be in one that
/// holds ten thousand, and finding each means walking through that. (Ids stay the same until the index is laid out anew,
/// which isn't done meanwhile; a dead one doesn't count.)
#[derive(Default)]
struct Found {
    /// By path, as they were asked for.
    folders: HashMap<String, u32>,
    /// The folders in one that was looked into before, by name; None the first time.
    inside: HashMap<u32, Option<HashMap<Vec<u8>, u32>>>,
}

impl Found {
    /// The folder at `path`, or the nearest above it that the index has, and how much of `path` that is.
    fn nearest(&mut self, idx: &Index, path: &str) -> Option<(u32, usize)> {
        // Up to one that is known, a root at the latest; then down again.
        let mut known = path;
        let mut e = loop {
            if let Some(&e) = self.folders.get(known).filter(|&&e| idx.is_alive(e)) {
                break e;
            }
            if let Some(r) = idx.roots.iter().find(|r| r.path.eq_ignore_ascii_case(known) && idx.is_alive(r.entry)) {
                break r.entry;
            }
            known = &known[..known.rfind('\\')?];
        };
        let mut at = known.len();
        while at < path.len() {
            let end = path[at + 1..].find('\\').map_or(path.len(), |i| at + 1 + i);
            let Some(c) = self.child(idx, e, &path.as_bytes()[at + 1..end]).filter(|&c| idx.is_dir(c)) else { break };
            (e, at) = (c, end);
            if end < 1024 {
                self.folders.insert(path[..end].to_string(), e); // (not each of the thousands in an absurdly deep one)
            }
        }
        Some((e, at))
    }

    fn child(&mut self, idx: &Index, folder: u32, name: &[u8]) -> Option<u32> {
        use std::collections::hash_map::Entry;
        let inside = match self.inside.entry(folder) {
            Entry::Vacant(first) => {
                first.insert(None);
                return idx.find_child(folder, name);
            }
            Entry::Occupied(again) => again.into_mut().get_or_insert_with(|| {
                let mut folders = HashMap::new();
                idx.children(folder).filter(|&c| idx.is_dir(c)).for_each(|c| _ = folders.entry(idx.name(c).to_vec()).or_insert(c));
                folders
            }),
        };
        // (Not among them: added since, or in another case.)
        inside.get(name).copied().filter(|&c| idx.is_alive(c)).or_else(|| idx.find_child(folder, name))
    }
}

/// How looking at a changed folder again went.
enum Looked {
    Done,
    /// SearchForm is closing.
    Stopped,
    /// The drive of this root isn't there: what is in the folder isn't known, and the index stays as it is.
    Away(String),
}

/// One batch of changed folders being looked at.
struct Batch<'a> {
    eng: &'a Engine,
    exclude: &'a [String],
    /// Lowercase paths of folders renamed into their name since.
    fresh: &'a HashSet<String>,
    /// Lowercase paths of folders that were read whole, being new: all that changed in them before is in the index.
    walked: HashSet<String>,
    found: Found,
    buf: Vec<u64>,
}

impl Batch<'_> {
    /// Lists one folder again and brings the index in line with it. New subfolders are read whole, and so is one that took
    /// the name of another.
    fn look(&mut self, path: &str) -> Looked {
        let (eng, exclude, fresh) = (self.eng, self.exclude, self.fresh);
        // The nearest folder the index has, at or above `path`, and its root.
        let path = path.trim_end_matches('\\');
        let (folder, fpath, root) = {
            let idx = eng.read();
            let Some((folder, len)) = self.found.nearest(&idx, path) else { return Looked::Done };
            let Some(root) = idx.root_of(folder) else { return Looked::Done };
            (folder, &path[..len], (root.entry, root.path.clone(), root.pool, root.sources.first().filter(|_| !root.pool).map(|s| s.volume.clone())))
        };
        let (top, root, pool, volume) = root;
        let there = || there(&root, volume.as_deref());
        let (listing, own) = match scan::list_folder(fpath.as_bytes(), &mut self.buf) {
            Ok(l) => l,
            Err(e) => {
                if !there() {
                    return Looked::Away(root);
                }
                // Gone (its parent's change will also arrive). Anything else (access) leaves the index alone.
                if matches!(e.raw_os_error(), Some(2 | 3)) && folder != top {
                    eng.write().kill(folder);
                }
                return Looked::Done;
            }
        };
        let child = |it: &Item| {
            let mut p = Vec::with_capacity(fpath.len() + 1 + it.name_len as usize);
            p.extend_from_slice(fpath.as_bytes());
            p.push(b'\\');
            p.extend_from_slice(listing.name(it));
            p
        };
        // On a drive's own root, the pool parts show through their pool.
        let hidden = folder == top && !pool && is_letter(&root);
        let hidden = |it: &Item| hidden && it.meta.attr & ATTR_DIR != 0 && scan::is_pool_part(listing.name(it));
        let link = |attr: u32| attr & ATTR_REPARSE != 0;
        // (Not said by the service; and an open link or cloud folder says it of what it stands for.)
        let own = own.filter(|m| !link(m.attr) && !link(eng.read().attr(folder))).or_else(|| scan::stat(fpath.as_bytes()));
        let (d, own) = {
            let idx = eng.read();
            let d = compare(&idx, folder, &listing, hidden, |it| !fresh.is_empty() && fresh.contains(&wtf8_lossy(&child(it)).to_lowercase()));
            (d, own.filter(|m| meta_differs(&idx.meta(folder), m)))
        };
        let mut adds: Vec<(Vec<u8>, Meta, Option<Tree>)> = Vec::new();
        for it in d.new.iter().map(|&i| &listing.items[i]) {
            let child = child(it);
            if it.meta.attr & ATTR_DIR != 0 && is_excluded(exclude, &child) {
                continue;
            }
            let tree = scan::descend(it).then(|| {
                self.walked.insert(wtf8_lossy(&child).to_lowercase());
                let skip = |p: &[u8]| is_excluded(exclude, p);
                scan::walk(&child, 2, &eng.stop, &AtomicU64::new(0), &skip)
            });
            adds.push((listing.name(it).to_vec(), it.meta, tree));
        }
        // A tree read in part must not go in as a whole one.
        if eng.stop.load(Ordering::Relaxed) {
            return Looked::Stopped;
        }
        if adds.iter().any(|a| a.2.as_ref().is_some_and(|t| t.cut)) && !there() {
            return Looked::Away(root);
        }
        if d.gone.is_empty() && d.changed.is_empty() && adds.is_empty() && own.is_none() {
            return Looked::Done;
        }
        self.bring_in(folder, d, adds, own);
        Looked::Done
    }

    /// Puts what is different in a folder in the index.
    fn bring_in(&self, folder: u32, d: Different, adds: Vec<(Vec<u8>, Meta, Option<Tree>)>, own: Option<Meta>) {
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
        let mut idx = self.eng.write();
        if !d.gone.is_empty() {
            idx.kill_all(&d.gone);
        }
        for (id, m) in d.changed {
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
            idx.set_meta(folder, m);
        }
    }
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
        let lately = |of: &HashMap<sort::SortKey, Instant>, k, secs| of.get(k).is_some_and(|t| t.elapsed().as_secs() < secs);
        let wanted = |k| force.contains(k) || lately(&used.searched, k, 600) || lately(&used.refreshed, k, 600);
        sort::PRESORTED.iter().filter(|k| wanted(k)).map(|k| (*k, force.contains(k) || lately(&used.searched, k, 10))).collect()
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

/// The index file: what is in it, and whether it is worth writing again while SearchForm runs.
struct Saved {
    /// The index's change count when it was written, and when that was.
    changes: u64,
    at: Instant,
    /// Its roots with journal positions: the next start goes on from those. (It reads any other root again.)
    roots: HashSet<String>,
    due: Due,
}

/// What a read makes of saving.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Due {
    No,
    /// The next start would have more to catch up on.
    Sometime,
    /// The next start would have to read a whole drive again.
    Now,
}

/// The least time between two saves because of a read, unless a crash would cost a whole drive.
const BETWEEN_SAVES: Duration = Duration::from_secs(15 * 60);

impl Saved {
    fn new(idx: &Index) -> Saved {
        Saved { changes: idx.changes, at: Instant::now(), roots: Saved::kept(idx), due: Due::No }
    }

    fn kept(idx: &Index) -> HashSet<String> {
        idx.roots.iter().filter(|r| !r.sources.is_empty()).map(|r| r.path.clone()).collect()
    }

    /// This root was read. (Without journal positions that is no reason to save: every start reads it.)
    fn read(&mut self, idx: &Index, root: &str) {
        if idx.roots.iter().any(|r| r.path == root && !r.sources.is_empty()) {
            self.due = self.due.max(if self.roots.contains(root) { Due::Sometime } else { Due::Now });
        }
    }

    /// Is it time, with the last save this long ago? (While other drives are being read, theirs is waited for.)
    fn is_due(&self, reading: bool, ago: Duration) -> bool {
        match self.due {
            Due::No => false,
            Due::Now if !reading => true,
            _ => ago > BETWEEN_SAVES,
        }
    }

    fn save(&mut self, eng: &Engine) {
        maintain_orders(eng, &KEPT, true);
        let idx = eng.read();
        let t = Instant::now();
        match store::save(&idx, &eng.db) {
            Ok(()) => {
                win::log(&format!("saved the index ({} entries) in {:.1?}; {} MB", idx.live, t.elapsed(), win::private_mb()));
                *self = Saved::new(&idx);
            }
            Err(e) => {
                win::log(&format!("saving the index failed: {e}"));
                (self.at, self.due) = (Instant::now(), self.due.min(Due::Sometime)); // (not over and over)
            }
        }
    }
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

/// How long a root isn't read again by itself after it took this long: a drive too busy to be followed would be read
/// without end.
fn rest(took: Duration) -> Duration {
    (took * 20).max(Duration::from_secs(60))
}

/// How often the index may be laid out anew, and is saved while running if the drives can't be read again in seconds.
/// If they can (the service is there), once a day is enough: it is also saved at every exit and when Windows shuts
/// down, and hundreds of megabytes every two hours wear out a disk for nothing.
const LOOK: Duration = Duration::from_secs(2 * 3600);
const DAY: Duration = Duration::from_secs(24 * 3600);

/// Changes waiting to be looked at: folders to list again, folders that took their name from another (lowercase), and
/// the stretches of journals (each with its root) that have been read once those have been.
#[derive(Default)]
struct Waiting {
    folders: BTreeSet<String>,
    fresh: HashSet<String>,
    read: Vec<(String, Span)>,
}

impl Waiting {
    /// Adds what came later.
    fn add(&mut self, later: Waiting) {
        self.folders.extend(later.folders);
        self.fresh.extend(later.fresh);
        later.read.into_iter().for_each(|(root, s)| self.add_read(root, s));
    }

    fn add_read(&mut self, root: String, s: Span) {
        // One that goes on where the last one of its journal ended makes that one longer.
        let last = self.read.iter_mut().rev().find(|(r, l)| *r == root && l.volume == s.volume);
        match last.filter(|(_, l)| l.journal == s.journal && l.to == s.from) {
            Some((_, l)) => l.to = s.to,
            None => self.read.push((root, s)),
        }
    }
}

/// The updater thread's state: what is read and watched, and what waits.
struct Updater {
    eng: Arc<Engine>,
    opts: Options,
    plans: Vec<Plan>,
    /// The volume at each root planned since the start (None: a folder added on its own), as long as it is there: a drive
    /// without a journal is read whenever it comes.
    seen: HashMap<String, Option<String>>,
    /// What is watched: root, and journal and folder on its volume (see [`Plan::followed`]). Each ends once this is set.
    watching: HashMap<(String, (String, String)), Arc<AtomicBool>>,
    /// Roots being read: since when, and whether by itself, because changes were missed. What changes under them waits in
    /// `held`: their old copy, or none, is about to go. So does what couldn't be looked at because the drive wasn't there,
    /// until it is again.
    running: HashMap<String, (Instant, bool)>,
    held: HashMap<String, Waiting>,
    /// Roots to read once more when the read under way is in: asked for (None), or changes were missed until then.
    again: HashMap<String, Option<Instant>>,
    /// When to try again what couldn't be read.
    retry: HashMap<String, Instant>,
    /// When the last read because of missed changes ended, how long it took, and when the next one is due (see [`rest`]).
    own: HashMap<String, (Instant, Duration)>,
    put_off: HashMap<String, Instant>,
    waiting: Waiting,
    first_waiting: Option<Instant>,
    last_event: Instant,
    /// The volumes at the last look, and when to plan again after they changed.
    mounted: Mounts,
    replan: Vec<Instant>,
    /// How often in a row that was done because of a drive that can be read but isn't planned (see `look_at_drives`).
    late: u8,
}

impl Updater {
    fn new(eng: Arc<Engine>, opts: Options) -> Updater {
        Updater {
            // (Before the plans: what comes in between is a change at the next look.)
            mounted: volumes::mounted().unwrap_or_default(),
            plans: plan(&opts),
            opts,
            eng,
            seen: HashMap::new(),
            watching: HashMap::new(),
            running: HashMap::new(),
            held: HashMap::new(),
            again: HashMap::new(),
            retry: HashMap::new(),
            own: HashMap::new(),
            put_off: HashMap::new(),
            waiting: Waiting::default(),
            first_waiting: None,
            last_event: Instant::now(),
            replan: Vec::new(),
            late: 0,
        }
    }

    fn planned(&self, root: &str) -> bool {
        self.plans.iter().any(|p| p.path.eq_ignore_ascii_case(root))
    }

    /// Plans anew. A drive planned before that Windows couldn't say anything about just then, but that is there and can be
    /// read, stays planned as it was: what is read of it, and what changes on it, isn't dropped for that. (One that is
    /// locked, or a card reader without a card, isn't planned: its files are those of a drive that is away.)
    fn plan_again(&mut self) {
        let mounts = volumes::mounted();
        let gone = |p: &Plan| {
            let there = self.opts.wants(&p.path, volumes::drive_type(&p.path)) && volumes::readable(&p.path);
            !there || mounts.as_ref().is_some_and(|m| volumes::gone(m, &p.path, p.volume.as_deref()))
        };
        self.plans = with_busy(plan(&self.opts), &self.plans, gone);
    }

    /// Reads roots the index doesn't have (or has from a journal that can't bring it up to date) and watches each.
    fn start_plans(&mut self) {
        let pools = self.plans.iter().filter(|p| p.pool()).cloned().collect();
        self.eng.set_status(|s| s.pools = pools);
        for p in self.plans.clone() {
            let came = self.meet(&p);
            let saved = self.eng.read().roots.iter().find(|r| r.path.eq_ignore_ascii_case(&p.path)).cloned();
            if up_to_date(saved.as_ref(), &p, came, journal_now) {
                self.watch_root(&p, &saved.unwrap_or_default().sources);
                continue;
            }
            if self.running.contains_key(&p.path) && !came {
                continue; // its read is under way
            }
            let had: Vec<(String, String)> = saved.iter().flat_map(|r| &r.sources).map(|s| (s.volume.clone(), s.prefix.clone())).collect();
            if let Some(r) = saved.filter(|r| !r.sources.is_empty()) {
                if !r.pool && !p.pool() && !p.sources.iter().any(|(v, _)| r.sources.iter().any(|s| s.volume == *v)) {
                    // Another drive's files aren't at this letter any more.
                    self.take_out(|x| x.path == r.path);
                }
                // Whatever is saved before this one is read must not pass for current.
                self.eng.write().roots.iter_mut().filter(|x| x.path == r.path).for_each(|x| x.sources.clear());
            }
            // Watched from before it is read, so nothing that happens meanwhile goes unseen. (A volume that had no journal
            // until now was watched as a folder tree.)
            let from = journal_positions(&p);
            self.end_watching(|root, x| root == p.path && !x.0.is_empty() && !had.contains(x));
            self.watch_root(&p, &from);
            if !self.read_root(&p, Some(from), false) {
                self.again.insert(p.path, None); // (begun before it was away: it may have ended there)
            }
        }
        self.note_away();
    }

    /// Notes what is at a root's path now; true if that wasn't there before. What is no longer followed under it isn't
    /// watched any more.
    fn meet(&mut self, p: &Plan) -> bool {
        let came = self.seen.insert(p.path.clone(), p.volume.clone()) != Some(p.volume.clone());
        let followed = p.followed();
        self.end_watching(|root, source| root == p.path && (came || !followed.contains(source)));
        came
    }

    fn end_watching(&mut self, which: impl Fn(&str, &(String, String)) -> bool) {
        self.watching.retain(|(root, source), ended| {
            let end = which(root, source);
            ended.fetch_or(end, Ordering::Relaxed);
            !end
        });
        self.eng.bell.ring();
    }

    /// Follows the journals of a root that aren't yet, from `from` (or from now).
    fn watch_root(&mut self, p: &Plan, from: &[Source]) {
        for source in p.followed() {
            let key = (p.path.clone(), source.clone());
            if self.watching.contains_key(&key) {
                continue;
            }
            let ended = Arc::new(AtomicBool::new(false));
            let (eng, root, e2) = (self.eng.clone(), p.path.clone(), ended.clone());
            let thread = std::thread::Builder::new().name(format!("watch {root}"));
            let started = if source.0.is_empty() {
                thread.spawn(move || keep_watching(&eng, &e2, |again| watch_tree(eng.clone(), root.clone(), e2.clone(), again)))
            } else {
                let saved = from.iter().find(|s| s.volume == source.0 && s.prefix == source.1).map(|s| (s.journal_id, s.next_usn));
                let now = if saved.is_some() { Now::Off } else { journal_now(&source.0) };
                let start = if let Now::Active { id, next, .. } = now { Some((id, next)) } else { saved };
                thread.spawn(move || {
                    keep_watching(&eng, &e2, |again| {
                        // (Again from where the index is.)
                        let start = if again { eng.position(&root, &source) } else { start };
                        watch_journal(eng.clone(), root.clone(), source.clone(), start, now == Now::Unknown || (again && start.is_none()), e2.clone())
                    })
                })
            };
            // (Not watched if that failed: the next look at the drives tries again.)
            if started.is_ok() {
                self.watching.insert(key, ended);
            }
        }
    }

    /// Reads a root in a thread of its own; false if one does already. `own`: because changes were missed.
    fn read_root(&mut self, p: &Plan, from: Option<Vec<Source>>, own: bool) -> bool {
        if self.running.contains_key(&p.path) {
            return false;
        }
        self.running.insert(p.path.clone(), (Instant::now(), own));
        self.retry.remove(&p.path);
        self.put_off.remove(&p.path);
        let (eng, plan, exclude) = (self.eng.clone(), p.clone(), self.opts.exclude.clone());
        let read = move || or_unread(&eng, plan.clone(), || index_root(eng.clone(), plan, exclude, from));
        if std::thread::Builder::new().name(format!("read {}", p.path)).spawn(read).is_err() {
            or_unread(&self.eng, p.clone(), || panic!("no thread to read {}", p.path));
        }
        true
    }

    fn on_dirty(&mut self, root: String, folders: Vec<String>, fresh: Vec<String>, read: Option<Span>) {
        let hold = self.running.contains_key(&root) || self.held.contains_key(&root);
        let to = if hold { self.held.entry(root.clone()).or_default() } else { &mut self.waiting };
        to.folders.extend(folders);
        to.fresh.extend(fresh.iter().map(|f| f.to_lowercase()));
        if let Some(s) = read {
            to.add_read(root, s);
        }
        self.first_waiting.get_or_insert_with(Instant::now);
        self.last_event = Instant::now();
    }

    /// A root has been read; true if the index has it now.
    fn on_indexed(&mut self, plan: Plan, tree: Tree, sources: Vec<Source>, method: Method, partial: bool) -> bool {
        let path = plan.path.clone();
        let read = self.running.remove(&path);
        self.eng.progress.lock().unwrap_or_else(|p| p.into_inner()).remove(&path);
        let again = self.again.remove(&path);
        match self.plans.iter().find(|p| p.path == path) {
            Some(p) if p.same_drive(&plan) => {}
            Some(_) => {
                self.on_rescan(&path, None); // another drive by now, or a pool with other disks: that is read
                return false;
            }
            None => {
                self.held.remove(&path); // left out in the options while it was read, or gone
                if self.seen.contains_key(&path) {
                    self.replan.push(Instant::now() + Duration::from_secs(10)); // (or only busy: then it is read again)
                }
                return false;
            }
        }
        let held = self.held.remove(&path).unwrap_or_default();
        let known = self.eng.read().roots.iter().any(|r| r.path.eq_ignore_ascii_case(&path));
        if partial {
            // An offline share, no access, a drive that went away meanwhile, or a pool without one of its disks.
            win::log(&format!("{path} couldn't be read{}; trying again in {} minutes", if tree.unread() { "" } else { " whole" }, RETRY.as_secs() / 60));
            self.retry.insert(path.clone(), Instant::now() + RETRY);
        } else if let Some((since, true)) = read {
            self.own.insert(path.clone(), (Instant::now(), since.elapsed()));
        }
        let goes_in = !partial || (plan.pool() && !known && !tree.unread());
        if goes_in {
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
        if let Some(missed) = again {
            self.on_rescan(&path, missed);
        }
        goes_in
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
        root.pool = plan.pool();
        root.transient = !plan.pool() && !plan.sources.is_empty() && sources.is_empty();
        root.sources = sources;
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

    /// Takes roots out of the index, and says which.
    fn take_out(&self, which: impl Fn(&Root) -> bool) -> Vec<String> {
        let out = self.copies(which);
        if !out.is_empty() {
            let mut idx = self.eng.write();
            for (path, below) in &out {
                win::log(&format!("{path} isn't indexed any more"));
                idx.roots.retain(|r| r.path != *path);
                idx.bury(below);
            }
        }
        out.into_iter().map(|r| r.0).collect()
    }

    /// Reads a root again: at once if it was asked for. If changes were `missed` until then, once it is time, and one more
    /// such request changes nothing before that.
    fn on_rescan(&mut self, root: &str, missed: Option<Instant>) {
        if let Some(until) = missed {
            if let Some((since, _)) = self.running.get(root) {
                // (One that began later has seen those.)
                if *since < until {
                    self.again.entry(root.to_string()).or_insert(missed);
                }
                return;
            }
            if let Some(when) = self.own.get(root).map(|(ended, took)| *ended + rest(*took)).filter(|when| *when > Instant::now()) {
                self.put_off.insert(root.to_string(), when);
                return;
            }
        }
        // A pool may have got a disk since it was planned.
        self.plan_again();
        let Some(p) = self.plans.iter().find(|p| p.path.eq_ignore_ascii_case(root)).cloned() else {
            if self.seen.contains_key(root) {
                self.put_off.insert(root.to_string(), Instant::now() + RETRY); // (it is only busy)
            }
            return;
        };
        self.meet(&p);
        self.watch_root(&p, &[]);
        if !self.read_root(&p, None, missed.is_some()) {
            self.again.insert(p.path, None);
        }
    }

    fn on_reconfigure(&mut self, new: Options) {
        let old = std::mem::replace(&mut self.opts, new);
        self.plan_again();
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
                self.on_rescan(&p.path, None);
            }
        }
    }

    /// Takes drives that aren't there out of the index because the window asks for it. True if any was.
    fn on_forget(&mut self, roots: &[String]) -> bool {
        self.plan_again();
        let out = self.take_out(|r| roots.iter().any(|x| x.eq_ignore_ascii_case(&r.path)) && !self.planned(&r.path));
        out.iter().for_each(|root| self.leave(root));
        self.note_away();
        !out.is_empty()
    }

    /// Takes roots out of the index that aren't asked for. A drive that isn't there now (or is locked) keeps its
    /// files, as in Everything, unless it is one that is read whole when it comes back anyway.
    fn prune(&mut self) {
        // One that can be read is of a kind that isn't wanted, or no drive of its own (`subst`, a network): else it has come
        // just now, or Windows' list of drives wasn't whole, and it is planned a little later (see `look_at_drives`).
        let other = |r: &Root| {
            volumes::readable(&r.path) && (!self.opts.wants(&r.path, volumes::drive_type(&r.path)) || volumes::mounted().is_some_and(|m| volumes::gone(&m, &r.path, None)))
        };
        let unwanted = |r: &Root| !is_letter(&r.path) || self.opts.skips(&r.path) || (r.transient && volumes::gone(&self.mounted, &r.path, None)) || other(r);
        let mut out = self.take_out(|r| !self.planned(&r.path) && unwanted(r));
        out.extend(self.seen.iter().filter(|(root, volume)| !self.planned(root) && (volume.is_none() || self.opts.skips(root))).map(|s| s.0.clone()));
        out.iter().for_each(|root| self.leave(root));
    }

    /// Forgets a root that is gone or not wanted: nothing watches it any more, and what waited to be looked at doesn't.
    /// (The index's journal positions are behind that, so it is seen when the drive is back.)
    fn leave(&mut self, root: &str) {
        self.end_watching(|r, _| r == root);
        self.seen.remove(root);
        self.held.remove(root);
        self.again.remove(root);
        self.own.remove(root);
        self.retry.remove(root);
        self.put_off.remove(root);
        self.eng.set_status(|s| {
            s.unread.retain(|r| r != root);
            s.methods.retain(|m| m.0 != root);
        });
    }

    /// Tells the window which drives of the index aren't there.
    fn note_away(&self) {
        let away: Vec<(String, u64)> = {
            let idx = self.eng.read();
            idx.roots.iter().filter(|r| !self.planned(&r.path)).map(|r| (r.path.clone(), idx.count_below(r.entry) as u64)).collect()
        };
        self.eng.set_status(|s| s.away = away);
    }

    fn look_at_drives(&mut self) {
        if let Some(now) = volumes::mounted().filter(|now| *now != self.mounted) {
            self.mounts_changed(now);
        }
        // A drive the index has that is there, but was locked or busy when it was planned: again once it can be read (not
        // for ever, if that doesn't help). Or it is planned by now, but hasn't been looked at: other requests plan as well.
        // Or a card was taken out of its reader, which itself stays at its letter.
        let late: Vec<String> = self.eng.read().roots.iter().map(|r| r.path.clone()).filter(|r| is_letter(r) && !self.planned(r) && !volumes::gone(&self.mounted, r, None)).collect();
        let late = late.iter().any(|r| volumes::readable(r));
        self.late = if late { self.late.saturating_add(1) } else { 0 };
        let empty = |p: &Plan| p.volume.is_some() && volumes::drive_type(&p.path) == DRIVE_REMOVABLE && !volumes::readable(&p.path);
        if (late && self.late <= 10) || self.plans.iter().any(|p| !self.seen.contains_key(&p.path) || empty(p)) {
            self.replan.push(Instant::now());
        }
        let due = |t: &Instant| *t <= Instant::now();
        if self.replan.iter().any(due) {
            self.replan.retain(|t| !due(t));
            self.plan_again();
            self.prune();
            self.start_plans();
        }
        // What waits for a drive that wasn't there.
        let back: Vec<String> = self.held.keys().filter(|r| !self.running.contains_key(*r) && there(r, self.seen.get(*r).and_then(|v| v.as_deref()))).cloned().collect();
        for w in back.iter().filter_map(|r| self.held.remove(r)) {
            self.waiting.add(w);
            self.first_waiting.get_or_insert_with(Instant::now);
        }
    }

    /// Drives came or went: plans again now, and twice more later (a new disk joins its pool a little after it came).
    /// Those that went aren't watched any more, whatever is planned: that misses a drive which is only busy.
    fn mounts_changed(&mut self, now: Mounts) {
        (self.mounted, self.late) = (now, 0);
        let t = Instant::now();
        self.replan = vec![t, t + Duration::from_secs(120), t + Duration::from_secs(1200)];
        let left = self.seen.iter().filter(|(root, v)| v.as_deref().is_some_and(|v| volumes::gone(&self.mounted, root, Some(v))));
        let left: Vec<String> = left.map(|s| s.0.clone()).collect();
        // Their files stay in the index, but for a drive that is read whole when it comes back anyway, and those at a
        // letter that another drive has now.
        self.take_out(|r| left.contains(&r.path) && (r.transient || volumes::taken(&self.mounted, &r.path)));
        left.iter().for_each(|root| self.leave(root));
    }

    /// Reads the roots whose time has come.
    fn read_due(&mut self) {
        let now = Instant::now();
        let due = |of: &HashMap<String, Instant>| of.iter().filter(|(_, t)| **t <= now).map(|(p, _)| p.clone()).collect::<Vec<_>>();
        for root in due(&self.retry) {
            self.retry.remove(&root);
            if let Some(p) = self.plans.iter().find(|p| p.path == root).cloned() {
                self.read_root(&p, None, false);
            }
        }
        for root in due(&self.put_off) {
            self.put_off.remove(&root);
            self.on_rescan(&root, Some(now));
        }
    }

    fn apply_waiting(&mut self) {
        let w = std::mem::take(&mut self.waiting);
        self.first_waiting = None;
        if std::env::var_os("SEARCHFORM_TRACE_MEM").is_some() {
            win::log(&format!("rescanning {} folders; {} MB", w.folders.len(), win::private_mb()));
        }
        // Parents sort before their children, so a new folder is read whole once, by its parent's listing.
        let mut batch = Batch { eng: &self.eng, exclude: &self.opts.exclude, fresh: &w.fresh, walked: HashSet::new(), found: Found::default(), buf: Vec::new() };
        // Roots whose drive went away meanwhile.
        let mut away: BTreeSet<String> = BTreeSet::new();
        for f in &w.folders {
            if is_excluded(&self.opts.exclude, f.as_bytes()) || covered(f, &batch.walked) || away.iter().any(|root| is_under(f.as_bytes(), root.as_bytes())) {
                continue;
            }
            match batch.look(f) {
                Looked::Done => {}
                Looked::Stopped => return, // the journal positions stay, so the next start looks at these folders again
                Looked::Away(root) => _ = away.insert(root),
            }
        }
        // One that isn't there now may have gone at any moment before, and another drive may have been listed in its place.
        // The same for a pool's disk: the pool was listed without what is on it.
        let volume = |root: &str| self.seen.get(root).and_then(|v| v.as_deref());
        let whole = |root: &str| self.plans.iter().filter(|p| p.path == root).flat_map(|p| &p.members).all(|m| scan::exists(m.volume.as_bytes()));
        for (root, _) in &w.read {
            let here = away.contains(root) || (there(root, volume(root)) && whole(root));
            if !here {
                away.insert(root.clone());
            }
        }
        // The index is now current up to these places in the journals.
        let (left, read): (Vec<_>, Vec<_>) = w.read.into_iter().partition(|(root, _)| away.contains(root));
        if !read.is_empty() {
            let mut idx = self.eng.write();
            for (root, read) in read {
                if let Some(r) = idx.roots.iter_mut().find(|r| r.path.eq_ignore_ascii_case(&root)) {
                    r.sources.iter_mut().for_each(|s| read.advance(s));
                }
            }
        }
        // What a drive that went away has changed is looked at once it is back. (Not for one that has left altogether: its
        // journal is read again then. Without a journal, its watcher has it read whole.)
        for (root, read) in left.into_iter().filter(|(root, _)| self.seen.contains_key(root)) {
            let held = self.held.entry(root.clone()).or_insert_with(|| {
                let under = |f: &&String| is_under(f.as_bytes(), root.as_bytes());
                Waiting { folders: w.folders.iter().filter(under).cloned().collect(), fresh: w.fresh.iter().filter(under).cloned().collect(), read: Vec::new() }
            });
            held.add_read(root, read);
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

    let mut u = Updater::new(eng.clone(), opts);
    u.prune();
    u.start_plans();

    let mut saved = Saved::new(&eng.read());
    let mut last_orders = Instant::now();
    let mut last_fold = Instant::now();
    let mut last_look = Instant::now();
    let mut next_tidy = Instant::now() + Duration::from_secs(60);
    // Someone searches: what waits is looked at now.
    let mut now = false;
    loop {
        let stopping = eng.stop.load(Ordering::Relaxed);
        // Until the changes that wait are due; a second at most, for everything else that is done here in time.
        let mut wait = Duration::from_secs(1);
        if let Some(first) = u.first_waiting {
            let (quiet, most) = eng.care().batch();
            wait = wait.min(quiet.saturating_sub(u.last_event.elapsed())).min(most.saturating_sub(first.elapsed()));
        }
        match rx.recv_timeout(wait) {
            Ok(Job::Dirty { root, folders, fresh, read }) => u.on_dirty(root, folders, fresh, read),
            Ok(Job::Indexed { plan, tree, sources, method, partial }) if !stopping => {
                let root = plan.path.clone();
                if u.on_indexed(plan, tree, sources, method, partial) {
                    saved.read(&eng.read(), &root);
                }
                (eng.notify)();
                if u.running.is_empty() {
                    tidy(&eng);
                }
            }
            Ok(Job::Indexed { .. }) => {}
            Ok(Job::Rescan { root, missed }) => u.on_rescan(&root, missed),
            Ok(Job::Reconfigure(new)) => {
                u.on_reconfigure(new);
                (eng.notify)();
            }
            Ok(Job::Forget(roots)) => {
                if u.on_forget(&roots) {
                    saved.save(&eng); // (at once: they must not be back after a crash)
                }
            }
            Ok(Job::Searched) => now = true,
            Ok(Job::Save) => saved.save(&eng),
            // Changes still waiting are in the journals after the saved positions: the next start reads them.
            Ok(Job::Quit) | Err(RecvTimeoutError::Disconnected) => {
                eng.stop.store(true, Ordering::Relaxed);
                win::foreground_thread(); // Setup, or Windows shutting down, waits for this
                if eng.read().changes != saved.changes {
                    saved.save(&eng);
                }
                return;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        if stopping {
            continue; // Quit is on its way
        }
        let care = eng.care();
        let (quiet, most) = care.batch();
        if u.first_waiting.is_some_and(|first| now || u.last_event.elapsed() >= quiet || first.elapsed() >= most) {
            let before = eng.read().changes;
            u.apply_waiting();
            if eng.read().changes != before {
                (eng.notify)();
            }
        }
        now = false;
        // Orders in use: folded when many changes wait, or every 30 seconds; looked at every two seconds. (Not while nobody
        // looks: the first search after that sorts the changes in.)
        if care != Care::Nobody && last_orders.elapsed() > Duration::from_secs(2) {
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
            u.read_due();
        }
        if saved.is_due(!u.running.is_empty(), saved.at.elapsed()) {
            saved.save(&eng);
        }
        if Instant::now() > next_tidy && u.running.is_empty() {
            next_tidy = Instant::now() + LOOK;
            tidy(&eng);
            let every = if mft::service_there() { DAY } else { LOOK };
            if saved.at.elapsed() > every && eng.read().changes != saved.changes {
                saved.save(&eng);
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
        let q = |text: &str| Query { text: text.into(), filter: String::new(), mods: Mods::default(), sort: sort::SortKey::Name, desc: false, refresh: false };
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
            let r = eng.search(&Query { text: text.into(), filter: String::new(), mods: Mods::default(), sort: sort::SortKey::Path, desc: false, refresh: false });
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

    fn source(volume: &str, prefix: &str, journal_id: u64, next_usn: i64) -> Source {
        Source { volume: volume.into(), prefix: prefix.into(), journal_id, next_usn }
    }

    /// A drive (`1:`: a letter no PC has) with journals on these volumes and folders of them.
    fn drive(path: &str, volume: &str, sources: &[(&str, &str)]) -> Plan {
        let sources = sources.iter().map(|(v, p)| (v.to_string(), p.to_string())).collect();
        Plan { path: path.into(), label: String::new(), volume: Some(volume.into()), members: Vec::new(), sources }
    }

    #[test]
    fn when_a_root_is_read() {
        let active = |id, first, next| move |_: &str| Now::Active { id, first, next };
        let journal = active(7, 100, 900);
        let ntfs = drive("1:", "a", &[("a", "")]);
        let saved = |sources: &[Source]| Some(Root { path: "1:".into(), sources: sources.to_vec(), ..Default::default() });
        let at = |id, usn| saved(&[source("a", "", id, usn)]);
        // Not in the index yet; in it, from where the journal goes on.
        assert!(!up_to_date(None, &ntfs, true, journal));
        for came in [true, false] {
            assert!(up_to_date(at(7, 500).as_ref(), &ntfs, came, journal), "the same drive, came: {came}");
        }
        assert!(up_to_date(at(7, 100).as_ref(), &ntfs, true, journal) && up_to_date(at(7, 900).as_ref(), &ntfs, true, journal));
        // The journal was made anew, no longer reaches back, is behind that point, or is gone.
        for (r, now) in [(at(6, 500), journal("")), (at(7, 99), journal("")), (at(7, 901), journal("")), (at(7, 500), Now::Off)] {
            assert!(!up_to_date(r.as_ref(), &ntfs, true, |_| now), "{r:?} {now:?}");
            assert!(up_to_date(r.as_ref(), &ntfs, false, |_| now), "its watcher asks for it while it is there");
        }
        assert!(up_to_date(at(7, 500).as_ref(), &ntfs, true, |_| Now::Unknown), "busy: its watcher finds out");
        // Another drive at the letter, with a journal or without.
        for now in [journal(""), Now::Off] {
            assert!(!up_to_date(at(7, 500).as_ref(), &drive("1:", "b", &[("b", "")]), true, |_| now));
        }
        assert!(!up_to_date(at(7, 500).as_ref(), &drive("1:", "b", &[]), true, journal), "one of another file system");
        // Without a journal: read when it comes (at a start, back after it was away, another one at its letter), then watched.
        for (p, now) in [(drive("1:", "a", &[]), journal("")), (ntfs.clone(), Now::Off), (ntfs.clone(), Now::Unknown)] {
            assert!(!up_to_date(saved(&[]).as_ref(), &p, true, |_| now) && up_to_date(saved(&[]).as_ref(), &p, false, |_| now), "{now:?}");
        }
        assert!(!up_to_date(saved(&[]).as_ref(), &ntfs, false, journal), "it has a journal by now");
        // A pool, with a disk more, one less, one that was taken out and put back in, and one without a journal.
        let part = |v: &'static str, p: &'static str| (v, p);
        let pool = |parts: &[(&str, &str)]| drive("1:", "pool", parts);
        let both = saved(&[source("a", r"\PoolPart.1", 7, 500), source("b", r"\PoolPart.2", 7, 600)]);
        let (a, b, c) = (part("a", r"\PoolPart.1"), part("b", r"\PoolPart.2"), part("c", r"\PoolPart.3"));
        for came in [true, false] {
            assert!(up_to_date(both.as_ref(), &pool(&[a, b]), came, journal));
            assert!(!up_to_date(both.as_ref(), &pool(&[a, b, c]), came, journal), "one more");
            assert!(!up_to_date(both.as_ref(), &pool(&[a]), came, journal), "one less");
            assert!(!up_to_date(both.as_ref(), &pool(&[a, ("b", r"\PoolPart.9")]), came, journal), "in again");
        }
        assert!(!up_to_date(both.as_ref(), &pool(&[a, b]), true, |v| if v == "b" { Now::Active { id: 8, first: 0, next: 900 } } else { journal(v) }), "one journal lost");
        let quiet = |v: &str| if v == "c" { Now::Off } else { journal(v) };
        assert!(!up_to_date(both.as_ref(), &pool(&[a, b, c]), true, quiet) && up_to_date(both.as_ref(), &pool(&[a, b, c]), false, quiet), "one without a journal");
    }

    #[test]
    fn who_cares() {
        let ago = |s| Some(Duration::from_secs(s));
        for (searched, refreshed, care) in [
            (None, None, Care::Nobody),
            (ago(1), None, Care::Searching),
            (ago(59), ago(1), Care::Searching),
            (ago(61), ago(1), Care::Showing),
            (None, ago(59), Care::Showing),
            (ago(61), ago(61), Care::Nobody),
        ] {
            assert_eq!(Care::of(searched, refreshed), care, "{searched:?} {refreshed:?}");
        }
        let ms = |(a, b): (Duration, Duration)| (a.as_millis(), b.as_millis());
        assert_eq!([Care::Searching, Care::Showing, Care::Nobody].map(|c| (ms(c.batch()), c.poll().as_millis())), [((200, 1000), 250), ((1000, 3000), 1000), ((2000, 10_000), 1000)]);
        // The window's own searches aren't someone's. Someone's first one has what waits looked at, and wakes who waits.
        let (eng, rx) = Engine::new(std::env::temp_dir().join("sf-engine-none.db"), Box::new(|| {}));
        let search = |refresh| eng.search(&Query { text: String::new(), filter: String::new(), mods: Mods::default(), sort: sort::SortKey::Name, desc: false, refresh });
        let heard = eng.bell.heard();
        search(true);
        assert_eq!((eng.care(), eng.bell.heard(), rx.try_iter().count()), (Care::Showing, heard, 0));
        let waiting = {
            let eng = eng.clone();
            std::thread::spawn(move || eng.bell.wait(Duration::from_secs(60), heard))
        };
        let t = Instant::now();
        search(false);
        assert_eq!(eng.care(), Care::Searching);
        assert!(matches!(rx.try_iter().collect::<Vec<_>>()[..], [Job::Searched]));
        waiting.join().unwrap();
        eng.bell.wait(Duration::from_secs(60), heard); // (it rang before this began to wait)
        assert!(t.elapsed() < Duration::from_secs(30));
        search(false);
        search(true);
        assert_eq!((eng.care(), rx.try_iter().count()), (Care::Searching, 0), "once");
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
    }

    /// Listings that differ at random from what the index has: what [`compare`] finds is what a name by name look finds.
    #[test]
    fn a_folder_and_its_listing() {
        let mut rng = Rng(7);
        for round in 0..400 {
            let mut x = Index::new();
            let top = x.add_root("1:", Meta::default());
            let meta = |rng: &mut Rng| {
                let dir = rng.below(3) == 0;
                Meta { size: if dir { 0 } else { rng.below(3) as u64 }, mtime: crate::index::filetime(1 + rng.below(3) as u32), ctime: 0, attr: if dir { ATTR_DIR } else { 0x20 } }
            };
            // Names that sort differently here and on the disk, in a base, after it, dead, and twice.
            let name = |rng: &mut Rng| ["a", "B", "a_b", "ab", "PoolPart.1x", "\u{fc}", "Z_", "zz"][rng.below(8)].repeat(1 + rng.below(3));
            for i in 0..rng.below(30) {
                let (n, m) = (name(&mut rng), meta(&mut rng));
                let e = x.push(top, n.as_bytes(), m);
                if rng.below(5) == 0 {
                    x.kill(e);
                }
                if i == 15 {
                    x.compact();
                }
            }
            let (mut l, mut listed) = (Listing::default(), HashSet::new());
            let here: Vec<u32> = x.children(top).collect();
            for i in 0..here.len() + rng.below(6) {
                let (n, m) = match here.get(i).filter(|_| rng.below(8) > 0) {
                    Some(&e) => (String::from_utf8(x.name(e).to_vec()).unwrap(), if rng.below(4) == 0 { meta(&mut rng) } else { x.meta(e) }),
                    None => (name(&mut rng), meta(&mut rng)),
                };
                if listed.insert(n.clone()) {
                    l.items.push(Item { name_start: l.names.len() as u32, name_len: n.len() as u32, meta: m, child: NONE, link: false });
                    l.names.extend_from_slice(n.as_bytes());
                }
            }
            if rng.below(2) == 0 {
                l.items.reverse();
            }
            let hidden = |l: &Listing, it: &Item| round % 2 == 0 && it.meta.attr & ATTR_DIR != 0 && scan::is_pool_part(l.name(it));
            let renamed = |l: &Listing, it: &Item| round % 3 == 0 && l.name(it).starts_with(b"a");
            let d = compare(&x, x.roots[0].entry, &l, |it| hidden(&l, it), |it| renamed(&l, it));
            // Everything it says, done: the folder is as listed, each name once.
            let after: BTreeSet<(Vec<u8>, u64, u32, bool)> = {
                let mut left: Vec<(Vec<u8>, Meta, bool)> = x.children(x.roots[0].entry).filter(|e| !d.gone.contains(e)).map(|e| (x.name(e).to_vec(), d.changed.iter().find(|c| c.0 == e).map_or(x.meta(e), |c| c.1), false)).collect();
                left.extend(d.new.iter().map(|&i| (l.name(&l.items[i]).to_vec(), l.items[i].meta, true)));
                let n = left.len();
                let set: BTreeSet<_> = left.into_iter().map(|(name, m, new)| (name, if m.attr & ATTR_DIR != 0 { 0 } else { m.size }, m.attr, new && m.attr & ATTR_DIR != 0)).collect();
                assert_eq!(set.len(), n, "round {round}: a name twice");
                set
            };
            let had = |it: &Item| x.children(x.roots[0].entry).any(|e| x.name(e) == l.name(it) && x.is_dir(e));
            let want = l.items.iter().filter(|it| !hidden(&l, it)).map(|it| {
                let dir = it.meta.attr & ATTR_DIR != 0;
                (l.name(it).to_vec(), if dir { 0 } else { it.meta.size }, it.meta.attr, dir && (renamed(&l, it) || !had(it)))
            });
            assert_eq!(after, want.collect(), "round {round}");
            assert!(d.changed.iter().all(|(e, m)| meta_differs(&x.meta(*e), m)), "round {round}: nothing changed there");
        }
    }

    /// Folders found while a batch is looked at are those the index has at that moment.
    #[test]
    fn folders_found_in_a_batch() {
        let mut x = Index::new();
        let dir = Meta { attr: ATTR_DIR, ..Default::default() };
        let mut rng = Rng(3);
        let mut all = vec![x.add_root("1:", dir), x.add_root(r"\\nas\media", dir), x.add_root(r"1:\in\own", dir)];
        for i in 0..600 {
            let (parent, name) = (all[rng.below(all.len())], ["In", "own", "a", "b", "\u{dc}"][rng.below(5)].as_bytes());
            if x.children(parent).any(|c| x.name(c) == name) {
                continue;
            }
            all.push(x.push(parent, name, if i % 9 == 0 { Meta::default() } else { dir }));
            if x.len() == 100 {
                x.compact();
                all = (0..x.len() as u32).filter(|&e| x.is_dir(e)).collect();
            } else if !x.is_dir(all[all.len() - 1]) {
                all.pop();
            }
        }
        let mut found = Found::default();
        for i in 0..4000 {
            let mut path = x.path(all[rng.below(all.len())]);
            for _ in 0..rng.below(3) {
                path = format!(r"{path}\{}", ["in", "OWN", "a", "x", "\u{fc}"][rng.below(5)]);
            }
            // One step up at a time, as it was done before.
            let mut p = path.as_str();
            let slow = loop {
                match x.lookup(p).filter(|&e| x.is_dir(e)) {
                    Some(e) => break Some((x.path(e), p.len())),
                    None => match p.rfind('\\') {
                        Some(i) => p = &p[..i],
                        None => break None,
                    },
                }
            };
            let fast = found.nearest(&x, &path);
            assert_eq!(fast.map(|(e, len)| (x.path(e).to_lowercase(), len)), slow.map(|(p, len)| (p.to_lowercase(), len)), "{path}");
            if i % 40 == 0 {
                // Some go, and others come in their place.
                let e = all[3 + rng.below(all.len() - 3)];
                let (parent, name) = (x.parent[e as usize], x.name(e).to_vec());
                x.kill(e);
                if x.is_alive(parent) {
                    all.push(x.push(parent, &name, dir));
                }
                all.retain(|&e| x.is_alive(e));
            }
        }
    }

    /// The index never claims to be further in a journal than what has been looked at.
    #[test]
    fn journal_positions_leave_no_gaps() {
        let span = |journal, from, to| Span { volume: "a".into(), journal, from, to };
        let mut s = source("a", "", 7, 100);
        for (read, at) in [(span(7, 100, 150), 150), (span(7, 120, 140), 150), (span(7, 151, 200), 150), (span(8, 150, 300), 150), (span(7, 150, 200), 200), (span(7, 90, 260), 260)] {
            read.advance(&mut s);
            assert_eq!(s.next_usn, at, "{read:?}");
        }
        span(7, 260, 900).advance(&mut Source { volume: "b".into(), ..s.clone() });
        let mut w = Waiting::default();
        for (root, read) in [("1:", span(7, 1, 5)), ("2:", span(7, 1, 3)), ("1:", span(7, 5, 9)), ("1:", span(7, 10, 12)), ("1:", span(8, 12, 13))] {
            w.add_read(root.into(), read);
        }
        let kept: Vec<_> = w.read.iter().map(|(r, s)| (r.as_str(), s.journal, s.from, s.to)).collect();
        assert_eq!(kept, [("1:", 7, 1, 9), ("2:", 7, 1, 3), ("1:", 7, 10, 12), ("1:", 8, 12, 13)]);
    }

    /// An updater without its loop, for an index saved nowhere, that has none of this PC's drives.
    fn idle_updater() -> (Updater, Receiver<Job>) {
        let opts = Options { skip: ('A'..='Z').map(|c| format!("{c}:")).collect(), ..Default::default() };
        let (eng, rx) = Engine::new(std::env::temp_dir().join("sf-engine-none.db"), Box::new(|| {}));
        (Updater::new(eng, opts), rx)
    }

    fn until(what: &str, ok: impl Fn() -> bool) {
        let t = Instant::now();
        while !ok() {
            assert!(t.elapsed() < Duration::from_secs(60), "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn drives_that_come_and_go() {
        let (mut u, rx) = idle_updater();
        let mounts = |at: &[(&str, &str)]| at.iter().map(|(v, l)| (v.to_string(), Some(vec![format!(r"{l}\")]))).collect::<Mounts>();
        // One with a journal, an image without one, a FAT drive, and one whose letter another drive gets.
        let plans = [drive("1:", "a", &[("a", "")]), drive("2:", "b", &[("b", "")]), drive("3:", "c", &[]), drive("4:", "d", &[("d", "")])];
        u.mounted = mounts(&[("a", "1:"), ("b", "2:"), ("c", "3:"), ("d", "4:")]);
        for p in &plans {
            let mut idx = u.eng.write();
            let top = idx.add_root(&p.path, Meta::default());
            idx.push(top, b"file.txt", Meta::default());
            let r = idx.roots.last_mut().unwrap();
            r.transient = p.path == "2:";
            if !r.transient && !p.sources.is_empty() {
                r.sources = vec![source(p.volume.as_ref().unwrap(), "", 7, 100)];
            }
            drop(idx);
            assert!(u.meet(p), "seen for the first time");
            assert!(!u.meet(p), "still there");
            u.watch_root(p, &[source(p.volume.as_ref().unwrap(), "", 7, 100)]);
        }
        u.plans = plans.to_vec();
        assert_eq!(u.watching.len(), 4);
        let roots = |u: &Updater| u.eng.read().roots.iter().map(|r| r.path.clone()).collect::<Vec<_>>();
        u.held.insert("1:".into(), Waiting::default());
        // Windows can't say where one is: nothing has gone.
        let mut unsure = u.mounted.clone();
        unsure[0].1 = None;
        u.mounts_changed(unsure);
        assert_eq!((roots(&u).len(), u.watching.len()), (4, 4));

        // They have gone, and it can't say where some other volume is: that isn't one at their letters.
        let mut now = mounts(&[("e", "4:"), ("f", "5:")]);
        now.push(("x".into(), None));
        u.mounts_changed(now);
        u.plans = vec![drive("4:", "e", &[("e", "")])];
        assert_eq!(roots(&u), ["1:", "3:"], "the image is out, and what another drive's letter had");
        assert!(u.watching.is_empty() && u.seen.is_empty() && u.held.is_empty() && !u.replan.is_empty());
        until("the watchers end", || Arc::strong_count(&u.eng) == 1);
        u.note_away();
        assert_eq!(u.eng.status().away, [("1:".to_string(), 1), ("3:".to_string(), 1)]);
        // Back: read again without a journal; with one, where the index stopped is asked for.
        assert!(plans.iter().all(|p| u.meet(p)));
        assert!(u.meet(&drive("3:", "x", &[])), "another drive at the same letter");
        assert!(rx.try_iter().all(|j| matches!(j, Job::Rescan { missed: Some(_), .. })));

        // Planned for another reason, but not looked at yet: that is done now.
        u.replan.clear();
        u.plans = vec![drive("6:", "g", &[])];
        u.look_at_drives();
        assert!(u.plans.is_empty(), "planned again (this PC has no such drive)");

        // What isn't there can be taken out, for good; what is planned can't.
        assert!(!u.on_forget(&["9:".into()]));
        assert!(u.on_forget(&["3:".into()]));
        assert_eq!((roots(&u), u.eng.status().away), (vec!["1:".to_string()], vec![("1:".to_string(), 1)]));
        // A start without the image: it isn't kept; the others are.
        for (root, transient) in [("2:", true), ("3:", false)] {
            let mut idx = u.eng.write();
            idx.add_root(root, Meta::default());
            idx.roots.last_mut().unwrap().transient = transient;
        }
        u.prune();
        assert_eq!(roots(&u), ["1:", "3:"]);
    }

    /// A drive that Windows can't say anything about for a moment isn't taken for one that isn't wanted: millions of files
    /// would leave the index, or not get into it.
    #[test]
    fn a_busy_drive_stays() {
        let (a, b, c) = (drive("1:", "a", &[("a", "")]), drive("2:", "b", &[]), drive("3:", "c", &[]));
        let folder = Plan { path: r"\\nas\media".into(), volume: None, ..a.clone() };
        let other = drive("2:", "x", &[]);
        let before = [a.clone(), b.clone(), c, folder.clone()];
        assert_eq!(with_busy(vec![other.clone()], &before, |p| p.path == "3:"), [other, a], "not a folder that isn't asked for any more");
        assert_eq!(with_busy(vec![folder.clone(), b.clone()], &[], |_| false), [folder, b]);

        let (mut u, _rx) = idle_updater();
        for root in ["C:", "1:", r"\\nas\media"] {
            u.eng.write().add_root(root, Meta::default());
        }
        let roots = |u: &Updater| u.eng.read().roots.iter().map(|r| r.path.clone()).collect::<Vec<_>>();
        // As if the plan had missed C:, which is there, and wanted.
        u.opts.skip.retain(|l| l != "C:");
        u.prune();
        assert_eq!(roots(&u), ["C:", "1:"], "one that is there, and one that is away");
        u.opts.skip.push("c:".into());
        u.prune();
        assert_eq!(roots(&u), ["1:"]);
        // Removable drives are only wanted if the options say so.
        let mut opts = Options { skip: vec![r"E:\".into()], ..Default::default() };
        assert!(opts.wants("C:", DRIVE_FIXED) && !opts.wants("e:", DRIVE_FIXED) && !opts.wants("F:", DRIVE_REMOVABLE) && !opts.wants("F:", volumes::DRIVE_REMOTE));
        opts.removable = true;
        assert!(opts.wants("F:", DRIVE_REMOVABLE) && !opts.wants("E:", DRIVE_REMOVABLE) && !opts.wants("F:", volumes::DRIVE_REMOTE));
    }

    /// The second drive that comes to a letter was taken for the first, and never read.
    #[test]
    fn another_drive_at_the_same_letter_is_read() {
        let (mut u, rx) = idle_updater();
        u.eng.write().add_root("1:", Meta::default());
        let reads = |u: &mut Updater, volume: &str| {
            u.plans = vec![drive("1:", volume, &[])];
            u.start_plans();
            let reading = !u.running.is_empty();
            while !u.running.is_empty() {
                if let Job::Indexed { plan, tree, sources, method, partial } = rx.recv_timeout(Duration::from_secs(60)).unwrap() {
                    assert!(partial, "there is no such drive");
                    u.on_indexed(plan, tree, sources, method, partial);
                }
            }
            reading
        };
        assert!(reads(&mut u, "a"), "the first look");
        assert!(!reads(&mut u, "a"), "still the same");
        assert!(reads(&mut u, "b"), "another one");
        assert!(!reads(&mut u, "b"));
        assert_eq!(u.watching.len(), 1, "one watcher a letter");
        u.leave("1:");
        assert!(reads(&mut u, "b"), "back after it was away");
        u.leave("1:");
    }

    /// What panics is said, and tried again.
    #[test]
    fn panics_are_not_the_end() {
        let (mut u, rx) = idle_updater();
        let p = drive("1:", "a", &[]);
        u.plans = vec![p.clone()];
        u.seen.insert("1:".into(), p.volume.clone());
        u.running.insert("1:".into(), (Instant::now(), false));
        u.eng.progress.lock().unwrap().insert("1:".into(), Arc::default());
        or_unread(&u.eng, p, || panic!("(a test)"));
        let Ok(Job::Indexed { plan, tree, sources, method, partial }) = rx.try_recv() else { panic!("nothing was said") };
        assert!(!u.on_indexed(plan, tree, sources, method, partial));
        let s = u.eng.status();
        assert!(s.indexing.is_empty() && s.unread == ["1:"] && u.retry.contains_key("1:") && u.running.is_empty());
        // A watcher goes on, and knows that it missed something.
        let (times, ended, done) = (std::cell::Cell::new(0), AtomicBool::new(false), AtomicBool::new(false));
        std::thread::scope(|s| {
            let (eng, done) = (&u.eng, &done);
            s.spawn(move || {
                // (It waits a minute, or until this.)
                while !done.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                    eng.bell.ring();
                }
            });
            keep_watching(eng, &ended, |again| {
                times.set(times.get() + 1);
                assert_eq!(again, times.get() > 1);
                assert!(times.get() == 3, "(a test)");
            });
            done.store(true, Ordering::Relaxed);
        });
        assert_eq!(times.get(), 3);
        // The updater itself: the window is told, and closing doesn't wait or save.
        let first = AtomicBool::new(true);
        let db = std::env::temp_dir().join(format!("sf-engine-dead-{}.db", std::process::id()));
        let eng = Engine::start(u.opts.clone(), db.clone(), Box::new(move || assert!(!first.swap(false, Ordering::Relaxed), "(a test)")));
        until("it is said", || eng.status().stopped);
        assert!(eng.status().indexing.is_empty() && eng.stop.load(Ordering::Relaxed));
        eng.shutdown();
        assert!(!db.exists());
    }

    /// A drive too busy to be followed is read again and again by itself, but not without end; one read for the user is
    /// never put off.
    #[test]
    fn missed_changes_are_read_in_time() {
        assert_eq!((rest(Duration::from_secs(1)), rest(Duration::from_secs(40))), (Duration::from_secs(60), Duration::from_secs(800)));
        let dir = std::env::temp_dir().join(format!("sf-engine4-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.to_string_lossy().into_owned();
        let (mut u, rx) = idle_updater();
        u.opts.folders.push(root.clone());
        let finish = |u: &mut Updater| loop {
            if let Job::Indexed { plan, tree, sources, method, partial } = rx.recv_timeout(Duration::from_secs(60)).unwrap() {
                return u.on_indexed(plan, tree, sources, method, partial);
            }
        };
        u.plans = plan(&u.opts);
        u.start_plans();
        let missed = || Some(Instant::now());
        // Changes were missed before the read under way began: it has them. While it is read for the first time: once more
        // at once. While that goes on: later, once.
        u.on_rescan(&root, Some(u.running[&root].0));
        assert!(u.again.is_empty());
        std::thread::sleep(Duration::from_millis(20));
        u.on_rescan(&root, missed());
        assert!(finish(&mut u) && u.running.len() == 1, "read again");
        std::thread::sleep(Duration::from_millis(20));
        for _ in 0..5 {
            u.on_rescan(&root, missed());
        }
        assert!(finish(&mut u) && u.running.is_empty());
        let due = u.put_off[&root];
        assert!(due > Instant::now() + Duration::from_secs(50));
        u.on_rescan(&root, missed());
        u.read_due();
        assert!(u.running.is_empty() && u.put_off == HashMap::from([(root.clone(), due)]), "still that one");
        // Known changes are looked at meanwhile.
        std::fs::write(dir.join("new.txt"), b"x").unwrap();
        u.on_dirty(root.clone(), vec![root.clone()], Vec::new(), None);
        u.apply_waiting();
        assert_eq!(u.eng.read().live, 2);
        // One in which nothing is different leaves the index as it is (and the window without a reason to search again).
        let before = u.eng.read().changes;
        u.on_dirty(root.clone(), vec![root.clone()], Vec::new(), None);
        u.apply_waiting();
        assert_eq!(u.eng.read().changes, before);
        u.on_rescan(&root, None);
        assert!(u.running.len() == 1 && u.put_off.is_empty(), "asked for: at once, and that covers what was missed");
        u.on_rescan(&root, None);
        assert!(finish(&mut u) && u.running.len() == 1, "asked for while it was read: once more at once");
        assert!(finish(&mut u) && u.running.is_empty() && u.again.is_empty());
        // Its time has come, but the drive is busy: later. Then it is read.
        u.own.clear();
        let folders = std::mem::take(&mut u.opts.folders);
        u.put_off.insert(root.clone(), Instant::now());
        u.read_due();
        assert!(u.running.is_empty() && u.put_off[&root] > Instant::now());
        u.opts.folders = folders;
        u.put_off.insert(root.clone(), Instant::now());
        u.read_due();
        assert!(u.running.len() == 1 && u.put_off.is_empty());
        assert!(finish(&mut u));
        u.leave(&root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_a_read_is_worth_saving_for() {
        let mut idx = Index::new();
        for root in ["1:", "2:", "3:"] {
            idx.add_root(root, Meta::default());
        }
        let mut saved = Saved::new(&idx);
        idx.roots[0].sources.push(source("a", "", 7, 1));
        let (short, long) = (Duration::from_secs(60), Duration::from_secs(1000));
        assert!(!saved.is_due(false, long), "nothing was read");
        // An image that comes and goes: never, however often.
        saved.read(&idx, "2:");
        assert!(!saved.is_due(false, long) && !saved.is_due(true, long));
        // A drive the file doesn't have: at once, but for others that are still being read.
        saved.read(&idx, "1:");
        assert!(saved.is_due(false, Duration::ZERO) && !saved.is_due(true, short) && saved.is_due(true, long));
        // It is in the file now: a quarter of an hour apart.
        saved = Saved::new(&idx);
        assert_eq!(saved.roots, HashSet::from(["1:".to_string()]));
        saved.read(&idx, "1:");
        saved.read(&idx, "2:");
        assert!(!saved.is_due(false, short) && saved.is_due(false, long) && saved.is_due(true, long));
        // One that couldn't be saved isn't tried again at once.
        idx.roots[2].sources.push(source("c", "", 7, 1));
        saved.read(&idx, "3:");
        assert!(saved.is_due(false, short));
        let (eng, _rx) = Engine::new(std::env::temp_dir().join("sf-no-such-folder:").join("x.db"), Box::new(|| {}));
        saved.save(&eng);
        assert!(!saved.is_due(false, short) && saved.is_due(false, long) && !saved.roots.contains("3:"));
    }

    /// A drive that goes away while its changes are looked at: they wait, and the index doesn't claim to have them.
    #[test]
    fn a_drive_vanishes_in_the_middle() {
        let dir = std::env::temp_dir().join(format!("sf-engine3-{}", std::process::id()));
        let elsewhere = dir.with_extension("away");
        for d in [&dir, &elsewhere] {
            let _ = std::fs::remove_dir_all(d);
        }
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let root = dir.to_string_lossy().into_owned();
        let (mut u, _rx) = idle_updater();
        {
            let mut idx = u.eng.write();
            let top = idx.add_root(&root, Meta::default());
            idx.push(top, b"sub", Meta { attr: ATTR_DIR, ..Default::default() });
            let r = idx.roots.last_mut().unwrap();
            (r.pool, r.sources) = (true, vec![source("a", "", 7, 100)]);
        }
        u.seen.insert(root.clone(), None);
        let state = |u: &Updater| (u.eng.read().live, u.eng.read().roots[0].sources[0].next_usn, u.held.len());
        let dirty = |u: &mut Updater, from, to| {
            let read = Span { volume: "a".into(), journal: 7, from, to };
            u.on_dirty(root.clone(), vec![format!(r"{root}\sub")], Vec::new(), Some(read));
            u.apply_waiting();
        };
        std::fs::rename(&dir, &elsewhere).unwrap();
        dirty(&mut u, 100, 200);
        assert_eq!(state(&u), (2, 100, 1), "nothing is taken for gone, or for looked at");
        dirty(&mut u, 200, 300);
        u.look_at_drives();
        assert_eq!(state(&u), (2, 100, 1), "still away");
        std::fs::rename(&elsewhere, &dir).unwrap();
        std::fs::write(dir.join("sub").join("new.txt"), b"x").unwrap();
        u.look_at_drives();
        u.apply_waiting();
        assert_eq!(state(&u), (3, 300, 0), "looked at now");
        // A pool that has lost a disk is there, but what it lists isn't all: that doesn't count either.
        let disk = elsewhere.join("disk");
        let member = Member { volume: format!(r"{}\", disk.to_string_lossy()), part: String::new(), label: String::new() };
        u.plans = vec![Plan { path: root.clone(), label: String::new(), volume: None, members: vec![member], sources: Vec::new() }];
        std::fs::remove_file(dir.join("sub").join("new.txt")).unwrap();
        dirty(&mut u, 300, 350);
        assert_eq!(state(&u), (2, 300, 1), "a file gone, for now");
        std::fs::create_dir_all(&disk).unwrap();
        std::fs::write(dir.join("sub").join("new.txt"), b"x").unwrap();
        u.look_at_drives();
        u.apply_waiting();
        assert_eq!(state(&u), (3, 350, 0), "it is back with the disk");
        let _ = std::fs::remove_dir_all(&elsewhere);
        u.plans.clear();
        // Its files are gone while it is there: that is a change.
        std::fs::remove_dir_all(dir.join("sub")).unwrap();
        dirty(&mut u, 350, 400);
        assert_eq!(state(&u), (1, 400, 0));

        // The same while it is read whole: what was read isn't all of it, and doesn't replace what the index has.
        for d in ["a", "b", "c"] {
            std::fs::create_dir_all(dir.join(d).join("x")).unwrap();
        }
        let vanish = |_: &[u8]| {
            let _ = std::fs::rename(&dir, &elsewhere);
            false
        };
        let tree = scan::walk(root.as_bytes(), 1, &AtomicBool::new(false), &AtomicU64::new(0), &vanish);
        assert!(tree.cut && tree.entries == 3 && !tree.unread());
        let p = Plan { path: root.clone(), label: String::new(), volume: None, members: Vec::new(), sources: Vec::new() };
        u.plans = vec![p.clone()];
        u.on_indexed(p, tree, Vec::new(), Method::Folders, true);
        assert_eq!((state(&u).0, u.eng.status().unread.len(), u.retry.len()), (1, 1, 1));
        let _ = std::fs::remove_dir_all(&elsewhere);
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
