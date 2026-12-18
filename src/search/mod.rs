//! Everything's search syntax, parsed into a tree.
//!
//! - space = AND, `|` = OR (binds tighter than AND), `!` = NOT, `< >` = group, `"..."` = phrase. `AND`, `OR`,
//!   `NOT` work as words too.
//! - `*` and `?` are wildcards; a term with a wildcard matches the whole name.
//! - A term with `\` matches the full path.
//! - Modifiers: `case:` `nocase:` `path:` `nopath:` `ww:` `wfn:` `regex:` `file:` `folder:` (also before a group).
//! - Functions: `ext:` `size:` `dm:` `dc:` `attrib:` `parent:` `len:` `depth:` `startwith:` `endwith:` `empty:`
//!   `root:` `dupe:` `sizedupe:`, and the macros `audio:` `zip:` `doc:` `exe:` `pic:` `video:`.

pub mod eval;
pub mod simd;
pub mod values;

use values::{parse_date_range, parse_number_range, parse_size_range};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub case: bool,
    pub path: bool,
    pub whole_word: bool,
    pub whole_name: bool,
    pub regex: bool,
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

    /// Matched against the full path rather than the name.
    pub fn on_path(&self) -> bool {
        self.mods.path || (!self.mods.regex && self.text.contains(['\\', '/']))
    }
}

/// What makes entries duplicates of each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dupe {
    /// The same name (case-insensitively).
    Name,
    /// The same size (files that aren't empty).
    Size,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateField {
    Modified,
    Created,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Leaf {
    Text(Text),
    /// Lowercase extensions without the dot.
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
    /// Name length in characters, inclusive.
    Len(u64, u64),
    /// Folders above the entry (a root has 0), inclusive.
    Depth(u64, u64),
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

    /// The positive text terms, for highlighting matches in results.
    pub fn highlights(&self, out: &mut Vec<Text>) {
        match self {
            Node::Leaf(Leaf::Text(t)) if !t.mods.regex => out.push(t.clone()),
            Node::And(v) | Node::Or(v) => v.iter().for_each(|n| n.highlights(out)),
            _ => {}
        }
    }
}

pub const AUDIO: &str = "aac;ac3;aif;aifc;aiff;amr;ape;au;cda;dts;fla;flac;it;m1a;m2a;m3u;m4a;m4b;m4p;mid;midi;mka;mod;mp2;mp3;mpa;ogg;opus;ra;rmi;snd;spc;umx;voc;wav;weba;wma;xm";
pub const ZIP: &str = "7z;ace;arj;bz2;cab;gz;gzip;jar;r00;r01;r02;r03;r04;r05;r06;r07;r08;r09;r10;r11;r12;r13;r14;r15;r16;r17;r18;r19;r20;r21;r22;r23;r24;r25;r26;r27;r28;r29;rar;tar;tgz;txz;xz;z;zip;zst";
pub const DOC: &str = "c;chm;cpp;csv;cxx;doc;docm;docx;dot;dotm;dotx;h;hpp;htm;html;hxx;ini;java;js;json;lua;md;mht;mhtml;odp;ods;odt;pdf;potx;potm;ppam;ppsm;ppsx;pps;ppt;pptm;pptx;rs;rtf;sldm;sldx;thmx;toml;txt;vsd;wpd;wps;wri;xlam;xls;xlsb;xlsm;xlsx;xltm;xltx;xml;yaml;yml";
pub const EXE: &str = "bat;cmd;com;cpl;exe;msc;msi;msix;ps1;scr;vbs";
pub const PIC: &str = "ani;avif;bmp;gif;heic;heif;ico;jfif;jpe;jpeg;jpg;jxl;pcx;png;psd;svg;tga;tif;tiff;webp;wmf";
pub const VIDEO: &str = "3g2;3gp;3gp2;3gpp;amv;asf;avi;bik;bin;divx;drc;dv;dvr-ms;evo;f4v;flv;gvi;gxf;m1v;m2t;m2ts;m2v;m4v;mkv;mov;mp2v;mp4;mp4v;mpeg;mpeg1;mpeg2;mpeg4;mpg;mpv2;mts;mtv;mxf;nsv;nuv;ogm;ogv;ogx;ps;rec;rm;rmvb;tod;ts;tts;vob;vro;webm;wm;wmv;wtv;xesc";

fn ext_list(s: &str) -> Vec<String> {
    s.split([';', ','])
        .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .collect()
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

/// Parses a search. `defaults` are the window's Match case / Match path / Whole word / Regex toggles. With regex
/// on, the whole search is one regular expression (as in Everything).
pub fn parse(query: &str, defaults: Mods) -> Result<Node, String> {
    if defaults.regex {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Node::All);
        }
        return Ok(Node::Leaf(Leaf::Text(Text { text: q.to_string(), kind: TextKind::Contains, mods: defaults })));
    }
    let mut p = Parser { s: query.as_bytes(), i: 0 };
    let node = p.and(defaults, false)?;
    Ok(node)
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

    /// The word starting here (up to whitespace), without consuming it.
    fn word(&self) -> &[u8] {
        let end = self.s[self.i..].iter().position(|b| b.is_ascii_whitespace()).map_or(self.s.len(), |p| self.i + p);
        &self.s[self.i..end]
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
            if self.word() == b"AND" {
                self.i += 3;
                continue;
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
            if self.peek() == Some(b'|') {
                self.i += 1;
                self.skip_ws();
            } else if self.word() == b"OR" {
                self.i += 2;
                self.skip_ws();
            } else {
                self.i = save;
                break;
            }
            if matches!(self.peek(), None | Some(b'>')) {
                break; // "a |" at the end: nothing to OR with
            }
            alts.push(self.unary(mods)?);
        }
        alts.retain(|a| *a != Node::All); // "jpg||png", "|jpg": an empty side adds nothing
        Ok(match alts.len() {
            0 => Node::All,
            1 => alts.pop().unwrap(),
            _ => Node::Or(alts),
        })
    }

    fn unary(&mut self, mods: Mods) -> Result<Node, String> {
        if self.peek() == Some(b'!') && self.s.get(self.i + 1).is_some_and(|b| !b.is_ascii_whitespace()) {
            self.i += 1;
            return Ok(Node::Not(Box::new(self.unary(mods)?)));
        }
        if self.word() == b"NOT" {
            self.i += 3;
            self.skip_ws();
            if self.peek().is_none() {
                return Ok(Node::All);
            }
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
            if !quoted && !compares && (b.is_ascii_whitespace() || b == b'|' || b == b'<' || b == b'>') {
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
        interpret(&text, mods)
    }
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
        "diacritics" | "nodiacritics" | "ascii" | "utf8" => {}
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

fn interpret(text: &str, mods: Mods) -> Result<Node, String> {
    let Some((name, value)) = text.split_once(':') else {
        return Ok(text_node(text.to_string(), mods));
    };
    let lname = name.to_ascii_lowercase();
    let mut m = mods;
    let mut filters = Vec::new();
    if apply_modifier(&lname, &mut m, &mut filters) {
        let rest = if value.is_empty() { Node::All } else { interpret(value, m)? };
        filters.push(rest);
        return Ok(Node::and(filters));
    }
    let v = unquote(value);
    let leaf = |l: Leaf| Ok(Node::Leaf(l));
    match lname.as_str() {
        "ext" => leaf(Leaf::Ext(ext_list(v))),
        "audio" => leaf(Leaf::Ext(ext_list(AUDIO))).map(|n| with_rest(n, v, m)),
        "zip" | "compressed" => leaf(Leaf::Ext(ext_list(ZIP))).map(|n| with_rest(n, v, m)),
        "doc" | "document" => leaf(Leaf::Ext(ext_list(DOC))).map(|n| with_rest(n, v, m)),
        "exe" | "executable" => leaf(Leaf::Ext(ext_list(EXE))).map(|n| with_rest(n, v, m)),
        "pic" | "picture" | "image" => leaf(Leaf::Ext(ext_list(PIC))).map(|n| with_rest(n, v, m)),
        "video" => leaf(Leaf::Ext(ext_list(VIDEO))).map(|n| with_rest(n, v, m)),
        "size" => {
            let (lo, hi) = parse_size_range(v).ok_or_else(|| format!("size: can't read \"{v}\""))?;
            leaf(Leaf::Size(lo, hi))
        }
        "dm" | "datemodified" | "dc" | "datecreated" => {
            let field = if lname.starts_with("dm") || lname == "datemodified" { DateField::Modified } else { DateField::Created };
            let (lo, hi) = parse_date_range(v).ok_or_else(|| format!("{name}: can't read \"{v}\""))?;
            leaf(Leaf::Date(field, lo, hi))
        }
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
        "len" => {
            let (lo, hi) = parse_number_range(v).ok_or_else(|| format!("len: can't read \"{v}\""))?;
            leaf(Leaf::Len(lo, hi))
        }
        "depth" | "parents" => {
            let (lo, hi) = parse_number_range(v).ok_or_else(|| format!("depth: can't read \"{v}\""))?;
            leaf(Leaf::Depth(lo, hi))
        }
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
        assert_eq!(p("a OR b"), Node::Or(vec![t("a"), t("b")]));
        assert_eq!(p("!a b"), Node::And(vec![Node::Not(Box::new(t("a"))), t("b")]));
        assert_eq!(p("NOT a"), Node::Not(Box::new(t("a"))));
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
    }
}
