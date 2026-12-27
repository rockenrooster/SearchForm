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

const NAMES: &[&str] = &[
    "a.txt", "b.txt", "ab.txt", "A b.txt", "a;b.txt", "notes.txt", "NOTES2.TXT", "notes", "img_0001.jpg", "IMG_0002.JPG",
    "img.png", "x y.doc", "xy.doc", "(2019) film.mkv", "film 2019.mkv", "film(2019).mkv", "film_2019.mkv", "film2019x.mkv",
    "\u{fc}ber.txt", "\u{dc}BER2.txt", "uber.txt", "\u{65e5}\u{672c}.txt", "\u{e9}.txt", "e\u{301}.txt", "e.txt", ".hidden", ".hidden.txt",
    "no_ext", "two.dots.tar.gz", "dup.txt", "#1.txt", "a&b.txt", "c+d.txt", "e-f.txt", "[1].txt", "{x}.txt", "a.b", "a.b.c",
    "long name with several words in it.mkv", "song.mp3", "clip.mp4", "doc.pdf", "app.exe", "archive.zip", "UPPER", "lower",
    "MiXeD.TxT", "100% sure.txt", "it's.txt", "~temp.tmp", "$cash.txt", "comma,separated.csv", "equals=sign.txt", "a..b.txt",
    "word1 word2.txt", "word1-word2.txt", "word1.word2.txt", "CamelCaseWord.txt", "12345.txt", "1.txt", "tab.TXT.bak",
];
/// Files named by their size (`s1024.bin`) and by their date in days or hours from now (`d-8.txt`, `h-5.txt`) or itself
/// (`d2020-05-06.txt`), in the folder `probe`.
const SIZES: &[usize] = &[
    0, 1, 99, 100, 999, 1000, 1001, 1023, 1024, 1025, 1500, 1536, 1537, 1587, 1588, 1638, 1639, 1700, 2000, 2047, 2048, 2049, 10_000, 102_400, 1_048_576,
];
const DAYS: &[i64] = &[-800, -500, -400, -364, -200, -60, -40, -20, -10, -8, -7, -6, -4, -3, -2, -1, 0, 1, 2, 3, 4, 10, 40, 400];
const HOURS: &[i64] = &[-71, -49, -47, -25, -23, -13, -5, -3, -2, -1, 1, 2, 5, 23, 25];
const OTHER: &str = "bin;ps;dat;dll;lnk;iso;msp;py;sys;log;cfg;amr;bdmv;d2v;dsa;dsm;dss;dsv;flc;fli;flic;hdmov;ifo;ivf;m2p;m4b;m4p;mpe;mpls;mpv4;pss;pva;qt;ram;ratdvd;rmm;roq;rpm;smil;smk;swf;tp;tpr;vp6;wmp;dng;cr2;nef;raw;eps;ai;epub;mobi;tex;xz;zst;lzh;deb;apk;app;gadget;wsf;reg;jse";
const FOLDERS: &[&str] = &["", "sub", "sub\\inner", "Sub2", "empty", "DUP", "\u{65e5}\u{672c} folder", "film (2019)", "notes", "x y", "sub\\a.txt folder"];

const SEARCHES: &[&str] = &[
    // text and operators
    "", "a", "img", "IMG_0001", "notes", "x y", "\"x y\"", "a b", "a|b", "a|b c", "<a|b> c", "a <b|c>", "!a", "!txt", "a !b", "!a !b", "jpg||png",
    "|jpg", "jpg|", "jpg | png", "a|", "!<a|b>", "NOT a", "a AND b", "a OR b", "a NOT b", "and", "or", "not", "a;b", "\"a;b\"", "a\"b", "\"a", "a\"", "\"\"",
    "a  b", "!!a", "! a", "a!b", "a <b", "a b>", "<>", "<a>", "<<a>|<b>>",
    // wildcards
    "*", "*.*", "*.jpg", "*.JPG", "img*", "*0001*", "?mg*", "*.???", "a*b", "a?b", "*txt", "txt*", "*.", "??.txt", "a*", "*a", "*.t*t", "**", "a**b", "?",
    // characters
    "(2019)", "2019", "[1]", "{x}", "#1", "a&b", "c+d", "e-f", "$", "%", "'", "~", ",", "=", ".", "..", "-", "_", ":", "a:b",
    // letters outside ASCII
    "\u{fc}ber", "\u{dc}BER", "uber", "\u{e9}", "e\u{301}", "\u{65e5}\u{672c}", "\u{65e5}",
    // modifiers
    "case:IMG", "case:img", "case:notes", "nocase:IMG", "ww:a", "ww:notes", "ww:2019", "ww:(2019)", "ww:word1", "ww:film", "ww:film2019x", "ww:\u{fc}ber",
    "wfn:notes.txt", "wfn:NOTES.TXT", "wfn:notes", "exact:notes", "wholeword:word2", "wholefilename:a.txt", "path:sub", "path:sub\\img", "path:notes", "nopath:sub",
    "diacritics:\u{fc}ber", "diacritics:uber", "case:\u{e9}", "case:ww:IMG", "ww:a ww:b", "ww:x", "ww:b", "ww:1", "ww:case", "ww:film 2019", "regex:^img", "regex:\\d{4}", "regex:^[^.]*$", "regex:\\.txt$", "case:regex:^IMG", "regex:^.{5}$", "regex:a.b", "regex:(a|b)\\.txt",
    "file:", "folder:", "file:a", "folder:a", "folder:sub", "file:<a|b>", "folder:<sub|notes>", "file:*.txt", "folders:notes", "files:notes",
    // paths
    "sub\\", "sub\\img", "\\sub\\", "sub\\inner\\", "\\img", "sub\\*.jpg", "sub\\*", "*\\sub\\*", "/sub/", "notes\\a", "x y\\", "\"x y\\\"", "film (2019)\\", "startwith:c:", "endwith:.jpg",
    "sub\\*.txt", "sub\\?.txt", "ub\\*", "sub\\**", "s*b\\*", "sub\\i*", "sub\\inner\\*", "*sub*\\*", "{name}\\*\\a.txt", "{name}\\**\\a.txt", "**\\a.txt", "*\\a.txt",
    "?:\\*\\a.txt", "path:*sub*", "path:*sub", "path:sub*", "path:a.txt", "path:*s*b*", "path:s?b", "sub*\\a.txt", "\\sub\\*", "sub/*", "sub\\*\\*", "*\\*\\*\\a.txt",
    "a.t*\\*", "s*b\\", "sub\\*\\", "c:", "c: s1.bin", "d: s1.bin", "startwith:c:\\", "wfn:sub\\a.txt", "wfn:sub\\*.txt", "ww:sub\\a", "ww:path:sub",
    "startwith:img", "endwith:.txt", "startwith:a", "endwith:b.txt", "sub\\ a", "parent:c:", "!sub\\",
    // functions
    "ext:jpg", "ext:JPG", "ext:jpg;png", "ext:txt;jpg", "ext:gz", "ext:tar.gz", "ext:", "ext:b", "ext:mkv 2019", "!ext:txt",
    "size:0", "size:empty", "size:>1kb", "size:<100", "size:1kb..3kb", "size:1000", "size:>=1000", "size:<=1000", "size:tiny", "size:small", "size:!=0", "size:100..", "size:..100", "size:1k", "size:>0.5kb",
    "size:>1kb file:", "file: size:1kb", "file: size:2kb", "file: size:1.5kb", "file: size:1.50kb", "file: size:1.55kb", "file: size:1.6kb", "file: size:!1kb", "file: size:!=1kb",
    "file: size:=1kb", "file: size:1kb-2kb", "file: size:1kb;2kb", "file: size:", "file: size:<=1k", "file: len:!=8", "file: len:", "file: !size:1kb",
    "ext:.txt", "ext:hidden", "ext:gz.bak", "ext:tar.gz.bak", "ext:;txt", "ext:.", "ext:tx?", "ext:t*", "ext:ext", "dm:today", "dm:yesterday", "dm:thisyear", "dm:lastyear", "dm:2020", "dm:2020-05", "dm:2020-05-06", "dm:>2020", "dm:<2021", "dm:2019..2020", "dm:>=2020-05-06", "dm:lastweek", "dc:today", "datemodified:2020",
    "attrib:h", "attrib:H", "attrib:r", "attrib:d", "attrib:rh", "attributes:h", "!attrib:d", "len:5", "len:>20", "len:<5", "len:5..6", "depth:8", "depth:>8", "parents:8", "empty:", "root:", "dupe:", "dupe: file:", "sizedupe:", "dupe: txt",
    "infolder:\"{folder}\\sub\"", "parent:\"{folder}\\sub\"", "parent:{folder}\\notes", "nosubfolders:{folder}", "infolder:{folder}",
    // dates counted from now, of the calendar, by name
    "dm:lastday", "dm:last24hours", "dm:last2days", "dm:last3days", "dm:pastweek", "dm:last2weeks", "dm:lastmonth", "dm:last2years", "dm:lasthour", "dm:last3hours", "dm:last90mins",
    "dm:prevday", "dm:prev2days", "dm:prevweek", "dm:prev2weeks", "dm:prevmonth", "dm:prev2months", "dm:prevyear", "dm:prev2years", "dm:prevhour", "dm:prev2hours",
    "dm:nextweek", "dm:next3days", "dm:nexthour", "dm:next2hours", "dm:next2weeks", "dm:nextmonth", "dm:next2months", "dm:comingweek", "dm:comingday", "dm:coming2hours", "dm:coming2weeks", "dm:coming3days",
    "dm:thisweek", "dm:thismonth", "dm:thishour", "dm:currentday", "dm:tomorrow", "dm:june", "dm:jun", "dm:november", "dm:january", "dm:thursday", "dm:fri", "dm:tue", "dm:sat", "dm:unknown", "dm:",
    "dm:!=2020", "dm:!2020", "dm:!=today", "dm:20200506", "dm:05/2020", "dm:2020-05-06T07", "dm:2020-05-06T12", "dm:12/17", "dm:today;2020", "dm:>last3days", "dm:<last3days", "dm:>prevweek", "dm:<prevweek",
    "dm:>7days", "dm:<thisweek", "dm:lastweek..today",
    // folders by what is in them
    "child:a.txt", "child:ext:mkv", "child:*.mkv", "childcount:0", "childcount:>15", "childfilecount:>20", "childfoldercount:1", "childfoldercount:>0", "childfilecount:0", "dupe: folder:", "depth:11", "depth:12",
    // macros
    "audio:", "zip:", "doc:", "exe:", "pic:", "video:", "video:film", "!pic:", "audio:|pic:",
    // several at once
    "img ext:jpg size:>1kb", "a|b ext:txt", "*.txt !notes", "ww:a|ww:b", "file: 2019 !film", "regex:^a ext:txt", "wfn:a.txt|wfn:b.txt", "size:<100 dm:2020", "case:A ext:txt",
];

/// xorshift64*: the same files every time.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n
    }
}

fn set_attributes(p: &Path, a: u32) {
    let w: Vec<u16> = p.to_string_lossy().encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated path.
    unsafe { windows_sys::Win32::Storage::FileSystem::SetFileAttributesW(w.as_ptr(), a) };
}

fn fill(folder: &Path) {
    let mut rng = Rng(7);
    let day = Duration::from_secs(86_400);
    let probe = folder.join("probe");
    std::fs::create_dir_all(probe.join("twin")).unwrap();
    std::fs::create_dir_all(folder.join("twin")).unwrap();
    let make = |name: String, size: usize, when: SystemTime| {
        let p = probe.join(name);
        std::fs::write(&p, vec![b'z'; size]).unwrap();
        std::fs::File::options().write(true).open(&p).unwrap().set_times(std::fs::FileTimes::new().set_modified(when)).unwrap();
    };
    for &s in SIZES {
        make(format!("s{s}.bin"), s, SystemTime::now() - day * 30);
    }
    for (what, unit, all) in [("d", day, DAYS), ("h", day / 24, HOURS)] {
        for &n in all {
            let when = if n < 0 { SystemTime::now() - unit * -n as u32 } else { SystemTime::now() + unit * n as u32 };
            make(format!("{what}{n}.txt"), 5, when);
        }
    }
    // One file of every kind the macros (`audio:`...) name, and a few they don't.
    let kinds = folder.join("kinds");
    std::fs::create_dir_all(&kinds).unwrap();
    for ext in [AUDIO, ZIP, DOC, EXE, PIC, VIDEO, OTHER].iter().flat_map(|l| l.split(';')) {
        std::fs::write(kinds.join(format!("m.{ext}")), b"").unwrap();
    }
    make("d2020-05-06.txt".into(), 5, SystemTime::UNIX_EPOCH + Duration::from_secs(1_588_766_400));
    for n in [".bashrc", "CamelCase.txt", "x_y.txt", "a-b_c.txt", "end.", "R AND B.mp3", "a.tar.gz.bak"] {
        make(n.into(), 5, SystemTime::now());
    }
    // Letters with and without their marks, and some that only look as if they had one.
    let letters = folder.join("letters");
    std::fs::create_dir_all(letters.join("dir.ext")).unwrap();
    for n in ["\u{439}\u{43e}\u{434}.txt", "\u{438}\u{43e}\u{434}.txt", "stra\u{df}e.txt", "strasse.txt", "s\u{f8}n.txt", "son.txt", "\u{142}\u{f3}d\u{17a}.txt", "lodz.txt",
        "ni\u{f1}o.txt", "nino.txt", "\u{c5}ngstr\u{f6}m.txt", "angstrom.txt", "\u{130}stanbul.txt", "\u{131}s\u{131}.txt", "isi.txt", "\u{1ec7}.txt", "caf\u{e9} \u{fc}ber.txt"] {
        std::fs::write(letters.join(n), b"x").unwrap();
    }
    let dates = [SystemTime::now(), SystemTime::now() - day, SystemTime::UNIX_EPOCH + Duration::from_secs(1_588_766_400), SystemTime::UNIX_EPOCH + Duration::from_secs(1_560_000_000)];
    for sub in FOLDERS {
        std::fs::create_dir_all(folder.join(sub)).unwrap();
    }
    for (i, sub) in FOLDERS.iter().enumerate() {
        let dir = folder.join(sub);
        if *sub == "empty" {
            continue;
        }
        for (j, name) in NAMES.iter().enumerate() {
            if (i + j) % FOLDERS.len() >= if i == 0 { FOLDERS.len() } else { 4 } {
                continue;
            }
            let p = dir.join(name);
            let size = [0, 1, 50, 99, 100, 1000, 1024, 2000, 4096, 70_000][rng.below(10)];
            if std::fs::write(&p, vec![b'z'; size]).is_err() {
                continue;
            }
            let when = dates[rng.below(dates.len())];
            if let Ok(f) = std::fs::File::options().write(true).open(&p) {
                let _ = f.set_times(std::fs::FileTimes::new().set_modified(when));
            }
            match rng.below(12) {
                0 => set_attributes(&p, 0x2 | 0x20),
                1 => set_attributes(&p, 0x1 | 0x20),
                2 => set_attributes(&p, 0x1 | 0x2 | 0x20),
                _ => {}
            }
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
    let searches: Vec<String> = if given.is_empty() { SEARCHES.iter().map(|s| s.to_string()).collect() } else { given };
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
