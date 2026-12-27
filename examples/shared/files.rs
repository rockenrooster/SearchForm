//! The files the search syntax is tried on: made in a folder by `examples/compare.rs`, and only in memory by the test in
//! `src/search/answers.rs`. And the searches, with what each has to find (`tests/searches.txt`).

/// A line for each search: the search, then what it finds without any toggle, with match case, whole words, match path
/// and match diacritics (`=`: the same as without), as places in the sorted list of [`files`].
pub const TABLE: &str = include_str!("../../tests/searches.txt");

/// The lines of [`TABLE`], each without its answers the search. (`{folder}` stands for the path of the test files' folder,
/// `{name}` for its name.)
pub fn lines() -> impl Iterator<Item = &'static str> {
    TABLE.lines().filter(|l| !l.starts_with("//"))
}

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
/// Kinds of files the macros (`audio:`...) don't name, or not all of which Everything's do.
const OTHER: &str = "bin;ps;dat;dll;lnk;iso;msp;py;sys;log;cfg;amr;bdmv;d2v;dsa;dsm;dss;dsv;flc;fli;flic;hdmov;ifo;ivf;m2p;m4b;m4p;mpe;mpls;mpv4;pss;pva;qt;ram;ratdvd;rmm;roq;rpm;smil;smk;swf;tp;tpr;vp6;wmp;dng;cr2;nef;raw;eps;ai;epub;mobi;tex;xz;zst;lzh;deb;apk;app;gadget;wsf;reg;jse";
const FOLDERS: &[&str] = &["", "sub", "sub\\inner", "Sub2", "empty", "DUP", "\u{65e5}\u{672c} folder", "film (2019)", "notes", "x y", "sub\\a.txt folder"];
/// Letters with and without their marks, and some that only look as if they had one.
const LETTERS: &[&str] = &[
    "\u{439}\u{43e}\u{434}.txt", "\u{438}\u{43e}\u{434}.txt", "stra\u{df}e.txt", "strasse.txt", "s\u{f8}n.txt", "son.txt", "\u{142}\u{f3}d\u{17a}.txt", "lodz.txt",
    "ni\u{f1}o.txt", "nino.txt", "\u{c5}ngstr\u{f6}m.txt", "angstrom.txt", "\u{130}stanbul.txt", "\u{131}s\u{131}.txt", "isi.txt", "\u{1ec7}.txt", "caf\u{e9} \u{fc}ber.txt",
];

/// When a file was changed: so many seconds from now, or since 1970.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum When {
    Now(i64),
    At(u64),
}

/// A test file, or a folder (which comes before what is in it).
#[derive(Clone, Debug, PartialEq)]
pub struct File {
    /// Below the folder of them all.
    pub path: String,
    pub dir: bool,
    pub size: usize,
    pub when: When,
    /// Windows' attributes, if they aren't a new file's.
    pub attr: Option<u32>,
}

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

/// All test files, sorted by path. `kinds`: the extensions the macros stand for.
pub fn files(kinds: &[&str]) -> Vec<File> {
    const DAY: i64 = 86_400;
    let mut all: std::collections::BTreeMap<String, File> = Default::default();
    let mut put = |path: String, dir: bool, size: usize, when: When, attr: Option<u32>| {
        // (One of a folder's name can't be made; one of an earlier file's name takes its place.)
        if dir || !all.get(&path).is_some_and(|f| f.dir) {
            all.insert(path.clone(), File { path, dir, size, when, attr });
        }
    };
    for sub in FOLDERS[1..].iter().copied().chain(["probe", "probe\\twin", "twin", "kinds", "letters", "letters\\dir.ext"]) {
        put(sub.to_string(), true, 0, When::Now(0), None);
    }
    for &s in SIZES {
        put(format!("probe\\s{s}.bin"), false, s, When::Now(-30 * DAY), None);
    }
    for (what, unit, some) in [("d", DAY, DAYS), ("h", DAY / 24, HOURS)] {
        for &n in some {
            put(format!("probe\\{what}{n}.txt"), false, 5, When::Now(n * unit), None);
        }
    }
    put("probe\\d2020-05-06.txt".into(), false, 5, When::At(1_588_766_400), None);
    for n in [".bashrc", "CamelCase.txt", "x_y.txt", "a-b_c.txt", "end", "R AND B.mp3", "a.tar.gz.bak"] {
        put(format!("probe\\{n}"), false, 5, When::Now(0), None);
    }
    for ext in kinds.iter().copied().chain([OTHER]).flat_map(|l| l.split(';')) {
        put(format!("kinds\\m.{ext}"), false, 0, When::Now(0), None);
    }
    for n in LETTERS {
        put(format!("letters\\{n}"), false, 1, When::Now(0), None);
    }
    let mut rng = Rng(7);
    let dates = [When::Now(0), When::Now(-DAY), When::At(1_588_766_400), When::At(1_560_000_000)];
    for (i, sub) in FOLDERS.iter().enumerate().filter(|(_, s)| **s != "empty") {
        for (j, name) in NAMES.iter().enumerate() {
            if (i + j) % FOLDERS.len() >= if i == 0 { FOLDERS.len() } else { 4 } {
                continue;
            }
            let path = if i == 0 { name.to_string() } else { format!("{sub}\\{name}") };
            let size = [0, 1, 50, 99, 100, 1000, 1024, 2000, 4096, 70_000][rng.below(10)];
            if FOLDERS.contains(&&path[..]) {
                continue; // (a folder has that name)
            }
            let when = dates[rng.below(dates.len())];
            let attr = match rng.below(12) {
                0 => Some(0x2 | 0x20),
                1 => Some(0x1 | 0x20),
                2 => Some(0x1 | 0x2 | 0x20),
                _ => None,
            };
            put(path, false, size, when, attr);
        }
    }
    all.into_values().collect()
}
