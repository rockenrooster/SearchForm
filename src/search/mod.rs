//! Everything's search syntax, parsed into a tree. (`examples/compare.rs` checks it against Everything itself.)
//!
//! - space = AND, `|` = OR (binds tighter than AND), `!` = NOT, `< >` = group, `"..."` = phrase.
//! - `*` and `?` are wildcards; a term with a wildcard matches the whole name.
//! - A term with `\` (or `c:`) matches the full path; there, `*` stays within one folder's name and `**` doesn't.
//! - Letters match with or without their marks (`uber` finds `über`) unless `diacritics:` is on.
//! - Modifiers: `case:` `path:` `ww:` `wfn:` `regex:` `diacritics:` (each also with `no`), `file:` `folder:`; also
//!   before a group.
//! - Functions: `ext:` `size:` `dm:` `dc:` `attrib:` `parent:` `len:` `depth:` `startwith:` `endwith:` `empty:`
//!   `root:` `child:` `childcount:` `childfilecount:` `childfoldercount:` `dupe:` `sizedupe:`, and the macros `audio:`
//!   `zip:` `doc:` `exe:` `pic:` `video:`.

#[cfg(test)]
mod answers;
pub mod eval;
pub mod simd;
pub mod values;

use values::{Clock, parse_date_range_with, parse_number_range, parse_size_range};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub case: bool,
    pub path: bool,
    pub whole_word: bool,
    pub whole_name: bool,
    pub regex: bool,
    /// Letters with marks (and `ø`, `ß`...) are letters of their own, not others as well.
    pub diacritics: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextKind {
    /// Anywhere in the name (or path).
    Contains,
    StartsWith,
    EndsWith,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Text {
    pub text: String,
    pub kind: TextKind,
    pub mods: Mods,
}

impl Text {
    pub fn has_wildcards(&self) -> bool {
        !self.mods.regex && self.text.contains(['*', '?'])
    }

    /// Matched against the full path rather than the name: with a `\`, a drive (`c:`), or a `**`, which spans folders.
    pub fn on_path(&self) -> bool {
        let t = &self.text;
        self.mods.path || (!self.mods.regex && (t.contains(['\\', '/']) || t.as_bytes().get(1) == Some(&b':') || t.contains("**")))
    }
}

/// What makes entries duplicates of each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dupe {
    /// The same name (case-insensitively).
    Name,
    /// The same size.
    Size,
}

/// What is counted in a folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Count {
    All,
    Files,
    Folders,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateField {
    Modified,
    Created,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Leaf {
    Text(Text),
    /// Lowercase extensions without the first dot (`tar.gz`); "" is a file without one.
    Ext(Vec<String>),
    /// Inclusive byte range (files).
    Size(u64, u64),
    /// FILETIME range, `lo <= t < hi`.
    Date(DateField, u64, u64),
    /// Attribute bits that must be set and must be clear.
    Attr(u32, u32),
    Folder,
    File,
    /// Direct children of this folder.
    Parent(String),
    /// Length of the name (true: of the full path) in characters, inclusive.
    Len(u64, u64, bool),
    /// Folders above the entry (a drive has 0), inclusive.
    Depth(u64, u64),
    /// Folders that something matching this is directly in.
    Child(Box<Node>),
    /// Folders with this many entries directly in them, inclusive.
    Children(Count, u64, u64),
    /// Folders with nothing in them.
    Empty,
    Root,
    /// Entries sharing a name or size with another result of the same search.
    Dupe(Dupe),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    All,
    Leaf(Leaf),
    Not(Box<Node>),
    And(Vec<Node>),
    Or(Vec<Node>),
}

impl Node {
    /// Nested ANDs are joined into one, so that a term worked out among the others (`dupe:`) sees all of them, also
    /// those of the filter button.
    pub fn and(items: Vec<Node>) -> Node {
        let mut all = Vec::with_capacity(items.len());
        for n in items {
            match n {
                Node::All => {}
                Node::And(v) => all.extend(v),
                n => all.push(n),
            }
        }
        match all.len() {
            0 => Node::All,
            1 => all.pop().unwrap(),
            _ => Node::And(all),
        }
    }

    fn or(mut alts: Vec<Node>) -> Node {
        match alts.len() {
            0 => Node::All,
            1 => alts.pop().unwrap(),
            _ => Node::Or(alts),
        }
    }

    /// The positive text terms, for highlighting matches in results.
    pub fn highlights(&self, out: &mut Vec<Text>) {
        match self {
            Node::Leaf(Leaf::Text(t)) if !t.mods.regex => out.push(t.clone()),
            Node::And(v) | Node::Or(v) => v.iter().for_each(|n| n.highlights(out)),
            _ => {}
        }
    }
}

pub const AUDIO: &str = "aac;ac3;aif;aifc;aiff;amr;ape;au;cda;dts;fla;flac;m1a;m2a;m3u;m4a;m4b;m4p;mid;midi;mka;mp2;mp3;mpa;ogg;opus;ra;rmi;snd;spc;umx;voc;wav;weba;wma;xm";
pub const ZIP: &str = "7z;ace;arj;bz2;cab;gz;gzip;jar;r00;r01;r02;r03;r04;r05;r06;r07;r08;r09;r10;r11;r12;r13;r14;r15;r16;r17;r18;r19;r20;r21;r22;r23;r24;r25;r26;r27;r28;r29;rar;tar;tgz;txz;xz;z;zip;zst";
pub const DOC: &str = "c;chm;cpp;csv;cxx;doc;docm;docx;dot;dotm;dotx;epub;h;hpp;htm;html;hxx;ini;java;js;json;lua;md;mht;mhtml;mobi;odp;ods;odt;pdf;potm;potx;ppam;pps;ppsm;ppsx;ppt;pptm;pptx;py;rs;rtf;sldm;sldx;thmx;toml;txt;vsd;wpd;wps;wri;xlam;xls;xlsb;xlsm;xlsx;xltm;xltx;xml;yaml;yml";
pub const EXE: &str = "bat;cmd;com;cpl;exe;msc;msi;msix;msp;ps1;scr;vbs";
pub const PIC: &str = "ani;avif;bmp;gif;heic;heif;ico;jfif;jpe;jpeg;jpg;jxl;pcx;png;psd;svg;tga;tif;tiff;webp;wmf";
pub const VIDEO: &str = "3g2;3gp;3gp2;3gpp;amv;asf;avi;bdmv;bik;d2v;divx;drc;dsa;dsm;dss;dsv;dv;dvr-ms;evo;f4v;flc;fli;flic;flv;gvi;gxf;hdmov;ifo;ivf;m1v;m2p;m2t;m2ts;m2v;m4v;mkv;mod;mov;mp2v;mp4;mp4v;mpe;mpeg;mpeg1;mpeg2;mpeg4;mpg;mpls;mpv2;mpv4;mts;mtv;mxf;nsv;nuv;ogm;ogv;ogx;pss;pva;qt;ram;ratdvd;rm;rmm;rmvb;roq;smil;smk;swf;tod;tp;tpr;ts;vob;vp6;vro;webm;wm;wmp;wmv;wtv;xesc";

fn ext_list(s: &str) -> Vec<String> {
    s.split([';', ',']).map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase()).collect()
}

/// `ext:`, with wildcards too (`ext:do?;xls*`).
fn ext_node(v: &str) -> Node {
    if !v.contains(['*', '?']) {
        return Node::Leaf(Leaf::Ext(ext_list(v)));
    }
    let any: Vec<String> = ext_list(v).iter().map(|e| regex::escape(e).replace(r"\*", "[^.]*").replace(r"\?", "[^.]")).collect();
    let mods = Mods { regex: true, ..Mods::default() };
    Node::and(vec![Node::Leaf(Leaf::File), text_node(format!(r"\.({})$", any.join("|")), mods)])
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    clock: &'a dyn Fn() -> Clock,
}

/// Parses a search. `defaults` are the window's Match case / Match path / Whole word / Regex toggles. With regex
/// on, the whole search is one regular expression (as in Everything).
pub fn parse(query: &str, defaults: Mods) -> Result<Node, String> {
    parse_at(query, defaults, &crate::win::clock)
}

/// [`parse`] with another clock than this PC's (asked only for a date).
pub fn parse_at(query: &str, defaults: Mods, clock: &dyn Fn() -> Clock) -> Result<Node, String> {
    if defaults.regex {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Node::All);
        }
        return Ok(Node::Leaf(Leaf::Text(Text { text: q.to_string(), kind: TextKind::Contains, mods: defaults })));
    }
    Parser { s: query.as_bytes(), i: 0, clock }.and(defaults, false)
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    /// (What ends a term in [`Parser::term`] must be skipped here, or the parser never gets past it.)
    fn skip_ws(&mut self) {
        while self.peek().is_some_and(|b| b.is_ascii_whitespace()) {
            self.i += 1;
        }
    }

    fn and(&mut self, mods: Mods, in_group: bool) -> Result<Node, String> {
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                None => break,
                Some(b'>') if in_group => break,
                Some(b'>') => {
                    self.i += 1; // a stray '>' is ignored
                    continue;
                }
                _ => {}
            }
            items.push(self.or(mods)?);
        }
        Ok(Node::and(items))
    }

    fn or(&mut self, mods: Mods) -> Result<Node, String> {
        let mut alts = vec![self.unary(mods)?];
        loop {
            let save = self.i;
            self.skip_ws();
            if self.peek() != Some(b'|') {
                self.i = save;
                break;
            }
            self.i += 1;
            self.skip_ws();
            if matches!(self.peek(), None | Some(b'>')) {
                break; // "a |" at the end: nothing to OR with
            }
            alts.push(self.unary(mods)?);
        }
        // "jpg||png", "|jpg": an empty side adds nothing. (Everything lists everything there, as you type.)
        alts.retain(|a| *a != Node::All);
        Ok(Node::or(alts))
    }

    fn unary(&mut self, mods: Mods) -> Result<Node, String> {
        if self.peek() == Some(b'!') && self.s.get(self.i + 1).is_some_and(|b| !b.is_ascii_whitespace()) {
            self.i += 1;
            return Ok(Node::Not(Box::new(self.unary(mods)?)));
        }
        if self.peek() == Some(b'<') {
            self.i += 1;
            let inner = self.and(mods, true)?;
            if self.peek() == Some(b'>') {
                self.i += 1;
            }
            return Ok(inner);
        }
        self.term(mods)
    }

    /// One term: text up to whitespace, `|`, `<` or `>` outside quotes.
    fn term(&mut self, mods: Mods) -> Result<Node, String> {
        let mut raw = Vec::new();
        let mut quoted = false;
        let mut any_quote = false;
        while let Some(b) = self.peek() {
            if b == b'"' {
                quoted = !quoted;
                any_quote = true;
                self.i += 1;
                continue;
            }
            // Right after a function's colon, < and > compare (size:>1mb) rather than group; a modifier's colon
            // followed by < still opens a group (case:<a|b>).
            let compares = raw.last() == Some(&b':')
                && (b == b'>' || (b == b'<' && modifiers_only(&String::from_utf8_lossy(&raw), mods).is_none()));
            // A regex has its own | < and >.
            if !quoted && !compares && (b.is_ascii_whitespace() || matches!(b, b'|' | b'<' | b'>') && !in_regex(&raw)) {
                break;
            }
            raw.push(b);
            self.i += 1;
        }
        let text = String::from_utf8_lossy(&raw).into_owned();
        // A modifier right before a group applies to the whole group: case:<a|b>
        if self.peek() == Some(b'<') {
            if let Some(m) = modifiers_only(&text, mods) {
                self.i += 1;
                let inner = self.and(m.0, true)?;
                if self.peek() == Some(b'>') {
                    self.i += 1;
                }
                return Ok(Node::and(vec![m.1, inner]));
            }
        }
        if any_quote && !text.contains(':') {
            return Ok(text_node(text, mods));
        }
        interpret(&text, mods, self.clock)
    }
}

/// Is this the start of a regular expression, after `regex:`?
fn in_regex(raw: &[u8]) -> bool {
    let text = String::from_utf8_lossy(raw);
    let (mut rest, mut mods) = (&text[..], Mods::default());
    while let Some((name, after)) = rest.split_once(':') {
        if !apply_modifier(&name.to_ascii_lowercase(), &mut mods, &mut Vec::new()) {
            break;
        }
        rest = after;
    }
    mods.regex && !rest.is_empty()
}

/// When `text` is nothing but modifiers ("case:", "file:path:"), the modifiers it sets and any filter it implies.
fn modifiers_only(text: &str, mut mods: Mods) -> Option<(Mods, Node)> {
    let mut rest = text;
    let mut filters = Vec::new();
    while !rest.is_empty() {
        let (name, after) = rest.split_once(':')?;
        if !apply_modifier(&name.to_ascii_lowercase(), &mut mods, &mut filters) {
            return None;
        }
        rest = after;
    }
    Some((mods, Node::and(filters)))
}

fn apply_modifier(name: &str, mods: &mut Mods, filters: &mut Vec<Node>) -> bool {
    match name {
        "case" => mods.case = true,
        "nocase" => mods.case = false,
        "path" => mods.path = true,
        "nopath" => mods.path = false,
        "ww" | "wholeword" | "wholewords" => mods.whole_word = true,
        "noww" | "nowholeword" | "nowholewords" => mods.whole_word = false,
        "wfn" | "wholefilename" | "exact" => mods.whole_name = true,
        "nowfn" | "nowholefilename" => mods.whole_name = false,
        "regex" => mods.regex = true,
        "noregex" => mods.regex = false,
        "file" | "files" => filters.push(Node::Leaf(Leaf::File)),
        "folder" | "folders" => filters.push(Node::Leaf(Leaf::Folder)),
        "diacritics" => mods.diacritics = true,
        "nodiacritics" => mods.diacritics = false,
        "ascii" | "utf8" => {}
        _ => return false,
    }
    true
}

fn text_node(text: String, mods: Mods) -> Node {
    if text.is_empty() {
        return Node::All;
    }
    Node::Leaf(Leaf::Text(Text { text, kind: TextKind::Contains, mods }))
}

/// Strips one pair of surrounding quotes from a function's value.
fn unquote(v: &str) -> &str {
    v.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(v)
}

/// A function's values: one, or several with `;` between them (any of them), each with a `!` if it must not be.
fn values(name: &str, v: &str, leaf: impl Fn(&str) -> Option<Leaf>) -> Result<Node, String> {
    let one = |part: &str| {
        let (not, value) = part.trim().strip_prefix('!').map_or((false, part), |p| (true, p));
        let l = Node::Leaf(leaf(value).ok_or_else(|| format!("{name}: can't read \"{v}\""))?);
        Ok(if not { Node::Not(Box::new(l)) } else { l })
    };
    Ok(Node::or(v.split(';').map(one).collect::<Result<_, String>>()?))
}

fn interpret(text: &str, mods: Mods, clock: &dyn Fn() -> Clock) -> Result<Node, String> {
    let Some((name, value)) = text.split_once(':') else {
        return Ok(text_node(text.to_string(), mods));
    };
    let lname = name.to_ascii_lowercase();
    let mut m = mods;
    let mut filters = Vec::new();
    if apply_modifier(&lname, &mut m, &mut filters) {
        let rest = if value.is_empty() { Node::All } else { interpret(value, m, clock)? };
        filters.push(rest);
        return Ok(Node::and(filters));
    }
    let v = unquote(value);
    let leaf = |l: Leaf| Ok(Node::Leaf(l));
    let date = |of: DateField| values(name, v, |v| parse_date_range_with(v, &clock()).map(|(lo, hi)| Leaf::Date(of, lo, hi)));
    match lname.as_str() {
        "ext" => Ok(ext_node(v)),
        "audio" => leaf(Leaf::Ext(ext_list(AUDIO))).map(|n| with_rest(n, v, m)),
        "zip" | "compressed" => leaf(Leaf::Ext(ext_list(ZIP))).map(|n| with_rest(n, v, m)),
        "doc" | "document" => leaf(Leaf::Ext(ext_list(DOC))).map(|n| with_rest(n, v, m)),
        "exe" | "executable" => leaf(Leaf::Ext(ext_list(EXE))).map(|n| with_rest(n, v, m)),
        "pic" | "picture" | "image" => leaf(Leaf::Ext(ext_list(PIC))).map(|n| with_rest(n, v, m)),
        "video" => leaf(Leaf::Ext(ext_list(VIDEO))).map(|n| with_rest(n, v, m)),
        "size" => values(name, v, |v| parse_size_range(v).map(|(lo, hi)| Leaf::Size(lo, hi))),
        "dm" | "datemodified" => date(DateField::Modified),
        "dc" | "datecreated" => date(DateField::Created),
        "attrib" | "attributes" | "attr" => {
            let (mut must, mut must_not) = (0u32, 0u32);
            let mut negate = false;
            for c in v.chars() {
                if c == '!' {
                    negate = true;
                    continue;
                }
                let bit = match c.to_ascii_uppercase() {
                    'R' => 0x1,
                    'H' => 0x2,
                    'S' => 0x4,
                    'D' => 0x10,
                    'A' => 0x20,
                    'N' => 0x80,
                    'T' => 0x100,
                    'P' => 0x200,
                    'L' => 0x400,
                    'C' => 0x800,
                    'O' => 0x1000,
                    'I' => 0x2000,
                    'E' => 0x4000,
                    'V' => 0x10000,
                    _ => return Err(format!("attrib: unknown attribute '{c}'")),
                };
                if negate { must_not |= bit } else { must |= bit }
                negate = false;
            }
            leaf(Leaf::Attr(must, must_not))
        }
        "parent" | "infolder" | "nosubfolders" => leaf(Leaf::Parent(v.trim_end_matches(['\\', '/']).to_string())),
        "len" => values(name, v, |v| parse_number_range(v).map(|(lo, hi)| Leaf::Len(lo, hi, m.path))),
        "depth" | "parents" => values(name, v, |v| parse_number_range(v).map(|(lo, hi)| Leaf::Depth(lo, hi))),
        "childcount" => values(name, v, |v| parse_number_range(v).map(|(lo, hi)| Leaf::Children(Count::All, lo, hi))),
        "childfilecount" => values(name, v, |v| parse_number_range(v).map(|(lo, hi)| Leaf::Children(Count::Files, lo, hi))),
        "childfoldercount" => values(name, v, |v| parse_number_range(v).map(|(lo, hi)| Leaf::Children(Count::Folders, lo, hi))),
        // A name in the folder, or a search of its own (`child:ext:mkv`).
        "child" => leaf(Leaf::Child(Box::new(interpret(value, Mods { whole_name: true, path: false, ..m }, clock)?))),
        "startwith" | "startswith" => Ok(kind_node(v, TextKind::StartsWith, m)),
        "endwith" | "endswith" => Ok(kind_node(v, TextKind::EndsWith, m)),
        "empty" => leaf(Leaf::Empty),
        "dupe" | "namedupe" if v.is_empty() || v.eq_ignore_ascii_case("name") => leaf(Leaf::Dupe(Dupe::Name)),
        "dupe" if v.eq_ignore_ascii_case("size") => leaf(Leaf::Dupe(Dupe::Size)),
        "sizedupe" => leaf(Leaf::Dupe(Dupe::Size)),
        "root" => leaf(Leaf::Root),
        _ => Ok(text_node(text.to_string(), mods)),
    }
}

fn kind_node(v: &str, kind: TextKind, mods: Mods) -> Node {
    if v.is_empty() {
        return Node::All;
    }
    Node::Leaf(Leaf::Text(Text { text: v.to_string(), kind, mods }))
}

/// `audio:beatles` = audio files named like "beatles".
fn with_rest(n: Node, rest: &str, mods: Mods) -> Node {
    if rest.is_empty() { n } else { Node::and(vec![n, text_node(rest.to_string(), mods)]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn odd_whitespace_and_empty_alternatives() {
        let text = |s: &str| Node::Leaf(Leaf::Text(Text { text: s.into(), kind: TextKind::Contains, mods: Mods::default() }));
        // A page break pasted from a document ends a term, as a space does (and the parser gets past it).
        assert_eq!(parse("a\u{c}b \u{c}", Mods::default()).unwrap(), Node::And(vec![text("a"), text("b")]));
        for q in ["jpg||png", "|jpg|png", "jpg|png|"] {
            assert_eq!(parse(q, Mods::default()).unwrap(), Node::Or(vec![text("jpg"), text("png")]), "{q}");
        }
        assert_eq!(parse("| |", Mods::default()).unwrap(), Node::All);
    }

    fn t(s: &str) -> Node {
        text_node(s.to_string(), Mods::default())
    }

    fn p(q: &str) -> Node {
        parse(q, Mods::default()).unwrap()
    }

    #[test]
    fn operators() {
        assert_eq!(p("a b"), Node::And(vec![t("a"), t("b")]));
        assert_eq!(p("a b|c d"), Node::And(vec![t("a"), Node::Or(vec![t("b"), t("c")]), t("d")]));
        assert_eq!(p("a | b"), Node::Or(vec![t("a"), t("b")]));
        assert_eq!(p("a OR NOT"), Node::And(vec![t("a"), t("OR"), t("NOT")]), "words, as in Everything");
        assert_eq!(p("!a b"), Node::And(vec![Node::Not(Box::new(t("a"))), t("b")]));
        assert_eq!(p("<a|b> c"), Node::And(vec![Node::Or(vec![t("a"), t("b")]), t("c")]));
        assert_eq!(p("\"foo bar\" x"), Node::And(vec![t("foo bar"), t("x")]));
        assert_eq!(p("   "), Node::All);
        assert_eq!(p("!"), t("!"));
    }

    #[test]
    fn modifiers_and_functions() {
        let case = Mods { case: true, ..Default::default() };
        assert_eq!(p("case:Foo"), text_node("Foo".into(), case));
        assert_eq!(p("case:<a|b>"), Node::Or(vec![text_node("a".into(), case), text_node("b".into(), case)]));
        assert_eq!(p("file:"), Node::Leaf(Leaf::File));
        assert_eq!(p("folder:x"), Node::And(vec![Node::Leaf(Leaf::Folder), t("x")]));
        assert_eq!(p("ext:jpg;PNG"), Node::Leaf(Leaf::Ext(vec!["jpg".into(), "png".into()])));
        assert_eq!(p("size:>1kb"), Node::Leaf(Leaf::Size(1025, u64::MAX)));
        assert_eq!(p("len:1;!=3"), Node::Or(vec![Node::Leaf(Leaf::Len(1, 1, false)), Node::Not(Box::new(Node::Leaf(Leaf::Len(3, 3, false))))]));
        assert!(matches!(p("ext:do?"), Node::And(v) if v.len() == 2));
        assert_eq!(p("attrib:H!S"), Node::Leaf(Leaf::Attr(0x2, 0x4)));
        assert_eq!(p("dupe:"), Node::Leaf(Leaf::Dupe(Dupe::Name)));
        assert_eq!(p("sizedupe:"), Node::Leaf(Leaf::Dupe(Dupe::Size)));
        assert_eq!(p("dupe:size"), Node::Leaf(Leaf::Dupe(Dupe::Size)));
        assert_eq!(p(r"parent:C:\Windows\"), Node::Leaf(Leaf::Parent(r"C:\Windows".into())));
        assert_eq!(p("c:\\windows"), t("c:\\windows"));
        assert_eq!(p("http://x"), t("http://x"));
        assert!(matches!(p("audio:beatles"), Node::And(v) if v.len() == 2));
        assert!(p("dm:today").ne(&Node::All));
        assert!(parse("size:abc", Mods::default()).is_err());
        let rx = parse("a.*b", Mods { regex: true, ..Default::default() }).unwrap();
        assert!(matches!(rx, Node::Leaf(Leaf::Text(ref x)) if x.mods.regex));
        let rx = Mods { regex: true, ..Default::default() };
        assert_eq!(p("regex:^(a|b)<x>$ c"), Node::And(vec![text_node("^(a|b)<x>$".into(), rx), t("c")]), "its own | < >");
        assert_eq!(p("regex:<a|b>"), Node::Or(vec![text_node("a".into(), rx), text_node("b".into(), rx)]));
    }
}
