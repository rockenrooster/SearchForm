//! Everything's search syntax, parsed into a tree. (`examples/compare.rs` checks it against Everything itself.)
//!
//! - space = AND, `|` = OR (binds tighter than AND), `!` = NOT, `< >` = group, `"..."` = phrase.
//! - `*` and `?` are wildcards; a term with a wildcard matches the whole name.
//! - A term with `\` (or `c:`) matches the full path; there, `*` stays within one folder's name and `**` doesn't.
//! - Letters match with or without their marks (`uber` finds `über`) unless `diacritics:` is on.
//! - Modifiers: `case:` `path:` `ww:` `prefix:` `suffix:` `wfn:` `regex:` `diacritics:` (each also with `no`), `file:`
//!   `folder:`; also before a group.
//! - Functions: `ext:` `size:` `dm:` `dc:` `attrib:` `name:` `stem:` `parentname:` `ancestorname:` `location:` `parent:`
//!   `ancestor:` `len:` `depth:` `startwith:` `endwith:` `empty:` `root:` `child:` `childcount:` `childfilecount:`
//!   `childfoldercount:` `dupe:` `sizedupe:` `unique:`, and the macros `audio:` `zip:` `doc:` `exe:` `pic:` `video:`.
//! - Their names can be written with hyphens: `date-modified:`, `child-count:`.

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
    /// Only where a word starts, or only where one ends (a whole word is both).
    pub prefix: bool,
    pub suffix: bool,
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

/// What of an entry a text is looked for in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Of {
    /// Its name, or its path if the text looks like one (see [`Text::on_path`]).
    Any,
    /// Its name, whatever the text looks like.
    Name,
    /// The name without its extension (a folder has none).
    Stem,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Text {
    pub text: String,
    pub kind: TextKind,
    pub of: Of,
    pub mods: Mods,
}

impl Text {
    pub fn has_wildcards(&self) -> bool {
        !self.mods.regex && self.text.contains(['*', '?'])
    }

    /// Matched against the full path rather than the name: with a `\`, a drive (`c:`), or a `**`, which spans folders.
    pub fn on_path(&self) -> bool {
        let t = &self.text;
        self.of == Of::Any && (self.mods.path || !self.mods.regex && (t.contains(['\\', '/']) || t.as_bytes().get(1) == Some(&b':') || t.contains("**")))
    }
}

/// What makes entries duplicates of each other: that all of these are the same.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Same {
    /// (In either case.)
    pub name: bool,
    pub size: bool,
    pub ext: bool,
    pub modified: bool,
    pub created: bool,
    pub attr: bool,
}

impl Same {
    /// `name;size`; nothing: the name.
    fn parse(v: &str) -> Option<Same> {
        let mut s = Same::default();
        for part in v.split([';', ',']).map(str::trim).filter(|p| !p.is_empty()) {
            *match &key(part)[..] {
                "name" => &mut s.name,
                "size" => &mut s.size,
                "ext" | "extension" => &mut s.ext,
                "dm" | "datemodified" => &mut s.modified,
                "dc" | "datecreated" => &mut s.created,
                "attrib" | "attributes" | "attr" => &mut s.attr,
                _ => return None,
            } = true;
        }
        Some(if s == Same::default() { Same { name: true, ..s } } else { s })
    }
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
    /// Everything in this folder, and in those in it.
    Under(String),
    /// What is directly in the folders that match this.
    In(Box<Node>),
    /// Everything below the folders that match this.
    Below(Box<Node>),
    /// Length of the name (true: of the full path), inclusive: in UTF-16 units, as Windows counts.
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
    /// Entries that share all of this with another result of the same search; true: those that don't.
    Dupe(Same, bool),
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

    /// The positive text terms (regexes too), for highlighting matches in results.
    pub fn highlights(&self, out: &mut Vec<Text>) {
        match self {
            Node::Leaf(Leaf::Text(t)) => out.push(t.clone()),
            // (What is above a file shows in its path.)
            Node::Leaf(Leaf::In(x) | Leaf::Below(x)) => {
                let from = out.len();
                x.highlights(out);
                out[from..].iter_mut().for_each(|t| (t.of, t.mods.path) = (Of::Any, true));
            }
            Node::And(v) | Node::Or(v) => v.iter().for_each(|n| n.highlights(out)),
            _ => {}
        }
    }
}

impl Node {
    /// The name of a function that a search asks for and that there isn't, with its colon. (Such a term finds nothing: no
    /// file has a `:` in its name.)
    pub fn unknown_function(&self) -> Option<&str> {
        match self {
            Node::Leaf(Leaf::Text(t)) if !t.mods.regex => {
                let (name, _) = t.text.split_once(':')?;
                (name.len() > 1 && name.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-')).then(|| &t.text[..=name.len()])
            }
            Node::Leaf(Leaf::Child(x) | Leaf::In(x) | Leaf::Below(x)) | Node::Not(x) => x.unknown_function(),
            Node::And(v) | Node::Or(v) => v.iter().find_map(Node::unknown_function),
            _ => None,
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
        return Ok(text_node(q.to_string(), defaults));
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
            // Right after a function's colon, < and > compare (size:>1mb) rather than group, if it is one that can be
            // compared: <a dupe:> is a group. A modifier's colon followed by < still opens one (case:<a|b>).
            let compares = raw.last() == Some(&b':')
                && (b == b'>' && can_compare(&raw) || (b == b'<' && modifiers_only(&String::from_utf8_lossy(&raw), mods).is_none()));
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

/// Does this end in the name of a function whose values are compared, with its colon?
fn can_compare(raw: &[u8]) -> bool {
    let text = String::from_utf8_lossy(raw);
    let name = text.trim_end_matches(':').rsplit(':').next().unwrap_or_default().to_string();
    matches!(
        &key(&name)[..],
        "size" | "dm" | "datemodified" | "dc" | "datecreated" | "len" | "namelen" | "namelength" | "fullpathlen" | "fullpathlength"
            | "depth" | "parents" | "parentcount" | "childcount" | "childfilecount" | "childfoldercount"
    )
}

/// Is this the start of a regular expression, after `regex:`?
fn in_regex(raw: &[u8]) -> bool {
    let text = String::from_utf8_lossy(raw);
    let (mut rest, mut mods) = (&text[..], Mods::default());
    while let Some((name, after)) = rest.split_once(':') {
        if !apply_modifier(&key(name), &mut mods, &mut Vec::new()) {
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
        if !apply_modifier(&key(name), &mut mods, &mut filters) {
            return None;
        }
        rest = after;
    }
    Some((mods, Node::and(filters)))
}

/// The name of a function, modifier or property as it is compared: in small letters, without hyphens.
fn key(name: &str) -> String {
    name.to_ascii_lowercase().replace('-', "")
}

fn apply_modifier(name: &str, mods: &mut Mods, filters: &mut Vec<Node>) -> bool {
    match name {
        "case" => mods.case = true,
        "nocase" => mods.case = false,
        "path" | "fullpath" => mods.path = true,
        "nopath" | "nofullpath" => mods.path = false,
        "ww" | "wholeword" | "wholewords" => mods.whole_word = true,
        "noww" | "nowholeword" | "nowholewords" => mods.whole_word = false,
        "prefix" => mods.prefix = true,
        "noprefix" => mods.prefix = false,
        "suffix" => mods.suffix = true,
        "nosuffix" => mods.suffix = false,
        "wfn" | "wholefilename" | "exact" | "whole" | "entire" => mods.whole_name = true,
        "nowfn" | "nowholefilename" | "noexact" | "nowhole" | "noentire" => mods.whole_name = false,
        "regex" => mods.regex = true,
        "noregex" => mods.regex = false,
        "file" | "files" => filters.push(Node::Leaf(Leaf::File)),
        "folder" | "folders" => filters.push(Node::Leaf(Leaf::Folder)),
        "diacritics" | "diac" => mods.diacritics = true,
        "nodiacritics" | "nodiac" => mods.diacritics = false,
        "ascii" | "utf8" => {}
        _ => return false,
    }
    true
}

fn text_node(text: String, mods: Mods) -> Node {
    text_of(Of::Any, text, mods)
}

fn text_of(of: Of, text: String, mods: Mods) -> Node {
    if text.is_empty() {
        return Node::All;
    }
    Node::Leaf(Leaf::Text(Text { text, kind: TextKind::Contains, of, mods }))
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
    let lname = key(name);
    let mut m = mods;
    let mut filters = Vec::new();
    if apply_modifier(&lname, &mut m, &mut filters) {
        let rest = if value.is_empty() { Node::All } else { interpret(value, m, clock)? };
        filters.push(rest);
        return Ok(Node::and(filters));
    }
    let v = unquote(value);
    let leaf = |l: Leaf| Ok(Node::Leaf(l));
    let length = |path: bool| values(name, v, |v| parse_number_range(v).map(|(lo, hi)| Leaf::Len(lo, hi, path)));
    let folder = || v.trim_end_matches(['\\', '/']).to_string();
    let twins = |what: &str, unique: bool| Same::parse(what).map(|s| Node::Leaf(Leaf::Dupe(s, unique))).ok_or_else(|| format!("{name}: can't read \"{v}\""));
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
        "name" => Ok(text_of(Of::Name, v.to_string(), m)),
        "stem" => Ok(text_of(Of::Stem, v.to_string(), m)),
        "parentname" => Ok(above(text_of(Of::Name, v.to_string(), m), Leaf::In)),
        "ancestorname" => Ok(above(text_of(Of::Name, v.to_string(), m), Leaf::Below)),
        "location" | "loc" => Ok(above(text_node(v.to_string(), Mods { path: true, ..m }), Leaf::In)),
        "parent" | "infolder" | "nosubfolders" => leaf(Leaf::Parent(folder())),
        "ancestor" => leaf(Leaf::Under(folder())),
        "len" => length(m.path),
        "namelen" | "namelength" => length(false),
        "fullpathlen" | "fullpathlength" => length(true),
        "depth" | "parents" | "parentcount" => values(name, v, |v| parse_number_range(v).map(|(lo, hi)| Leaf::Depth(lo, hi))),
        "childcount" => values(name, v, |v| parse_number_range(v).map(|(lo, hi)| Leaf::Children(Count::All, lo, hi))),
        "childfilecount" => values(name, v, |v| parse_number_range(v).map(|(lo, hi)| Leaf::Children(Count::Files, lo, hi))),
        "childfoldercount" => values(name, v, |v| parse_number_range(v).map(|(lo, hi)| Leaf::Children(Count::Folders, lo, hi))),
        // A name in the folder, or a search of its own (`child:ext:mkv`).
        "child" => leaf(Leaf::Child(Box::new(interpret(value, Mods { whole_name: true, path: false, ..m }, clock)?))),
        "startwith" | "startswith" => Ok(kind_node(v, TextKind::StartsWith, m)),
        "endwith" | "endswith" => Ok(kind_node(v, TextKind::EndsWith, m)),
        "empty" => leaf(Leaf::Empty),
        "dupe" => twins(v, false),
        "unique" => twins(v, true),
        "namedupe" => twins("name", false),
        "sizedupe" => twins("size", false),
        "dmdupe" => twins("dm", false),
        "dcdupe" => twins("dc", false),
        "attribdupe" => twins("attrib", false),
        "root" => leaf(Leaf::Root),
        _ => Ok(text_node(text.to_string(), mods)),
    }
}

fn kind_node(v: &str, kind: TextKind, mods: Mods) -> Node {
    if v.is_empty() {
        return Node::All;
    }
    Node::Leaf(Leaf::Text(Text { text: v.to_string(), kind, of: Of::Any, mods }))
}

/// What is `within` the folders that match `x`; everything, while that is still empty.
fn above(x: Node, within: impl Fn(Box<Node>) -> Leaf) -> Node {
    if x == Node::All { x } else { Node::Leaf(within(Box::new(x))) }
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
        let text = |s: &str| text_node(s.into(), Mods::default());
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
        // A function that ends a group, and one whose value starts like the end of one.
        assert_eq!(p("<a dupe:> b"), Node::And(vec![t("a"), p("dupe:"), t("b")]));
        assert_eq!(p("<a|ext:>|b"), Node::Or(vec![Node::Or(vec![t("a"), p("ext:")]), t("b")]));
        assert_eq!(p("<a size:>1kb> b"), Node::And(vec![t("a"), p("size:>1kb"), t("b")]));
        assert_eq!(p("!<path:child-count:>=3>"), Node::Not(Box::new(p("childcount:>=3"))));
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
        let (by_name, by_size) = (Same { name: true, ..Same::default() }, Same { size: true, ..Same::default() });
        assert_eq!(p("dupe:"), Node::Leaf(Leaf::Dupe(by_name, false)));
        assert_eq!(p("sizedupe:"), Node::Leaf(Leaf::Dupe(by_size, false)));
        assert_eq!(p("dupe:size"), Node::Leaf(Leaf::Dupe(by_size, false)));
        assert_eq!(p("unique:Size;name"), Node::Leaf(Leaf::Dupe(Same { size: true, ..by_name }, true)));
        assert_eq!(p("dupe:size;"), p("dupe:size"), "the next one is still to be typed");
        assert!(parse("dupe:colour", Mods::default()).is_err());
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

    #[test]
    fn other_names_for_the_same() {
        for (one, other) in [
            ("child-count:3", "childcount:3"),
            ("Date-Modified:2020", "dm:2020"),
            ("whole-words:a", "ww:a"),
            ("no-case:a", "nocase:a"),
            ("start-with:a", "startwith:a"),
            ("whole:a.txt", "wfn:a.txt"),
            ("entire:a.txt", "wfn:a.txt"),
            ("diac:e", "diacritics:e"),
            ("namelen:>3", "len:>3"),
            ("path:name-length:>3", "len:>3"),
            ("full-path-length:>3", "path:len:>3"),
            ("parent-count:2", "depth:2"),
            ("fullpath:a", "path:a"),
            ("loc:a", "location:a"),
            ("dupe:date-modified;Size", "dupe:size;dm"),
            ("name-dupe:", "dupe:name"),
        ] {
            assert_eq!(p(one), p(other), "{one}");
        }
        assert_eq!(p("name:"), Node::All, "while the text is still to be typed");
        assert_eq!(p("location: parentname:"), Node::All);
    }

    #[test]
    fn functions_there_are_not() {
        let unknown = |q: &str| p(q).unknown_function().map(String::from);
        for (q, name) in [("width:>100", "width:"), ("a|!date-accessed:today", "date-accessed:"), ("child:foo:x", "foo:"), ("path:foo:x", "foo:"), ("<a <http://b>>", "http:")] {
            assert_eq!(unknown(q).as_deref(), Some(name), "{q}");
        }
        for q in ["", "a", "c:", r"c:\a", "ext:txt", "regex:foo:x", "a:b", "12:30", ":x", "dm:2020-05-06t12:30"] {
            assert_eq!(unknown(q), None, "{q}");
        }
    }
}
