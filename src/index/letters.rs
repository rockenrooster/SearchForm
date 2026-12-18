//! Letters that count as others in a search: `uber` finds `über`, `lodz` finds `łódź`, `strasse` finds `straße`, as
//! in Everything (unless "Match diacritics" is on). The few names that hold such letters are kept a second time, the
//! way they are searched for, so that the scan over all names stays one over plain bytes.

use std::sync::LazyLock;

use super::decode;

/// What letters count as, then `=` and those letters (Unicode's decompositions without the marks, and letters with a
/// stroke or a hook, which have none). Capitals follow from their small letters.
const SAME: &str = "\
0=⁰₀０ 1=¹₁①１ 2=²₂②２ 3=³₃③３ 4=⁴₄④４ 5=⁵₅⑤５ 6=⁶₆⑥６ 7=⁷₇⑦７ 8=⁸₈⑧８ 9=⁹₉⑨９ A=Å Dz=ǅǲ I=İ K=K Lj=ǈ Nj=ǋ \
SS=ẞ a=ªàáâãäåāăąǎǟǡǻȁȃȧḁạảấầẩẫậắằẳẵặⱥａ ae=æǣǽ b=ƀƃɓḃḅḇｂ c=çćĉċčƈȼɕḉｃ d=ðďđƌȡɖɗḋḍḏḑḓｄ dz=ǆǳ \
e=èéêëēĕėęěȅȇȩɇɛḕḗḙḛḝẹẻẽếềểễệｅ f=ƒḟｆ ff=ﬀ ffi=ﬃ ffl=ﬄ fi=ﬁ fl=ﬂ g=ĝğġģǥǧǵɠɡḡｇ h=ĥħȟɦḣḥḧḩḫẖⱨｈ hv=ƕ \
i=ìíîïĩīĭįıǐȉȋɨɩḭḯỉịⁱｉ ij=ĳ j=ĵǰȷɉⱼｊ k=ķƙǩḱḳḵⱪｋ l=ĺļľŀłƚȴɫɭḷḹḻḽⱡｌ lj=ǉ m=ɱḿṁṃｍ n=ñńņňŉŋƞǹȵɲɳṅṇṉṋⁿｎ nj=ǌ \
o=ºòóôõöøōŏőơǒǫǭǿȍȏȫȭȯȱṍṏṑṓọỏốồổỗộớờởỡợｏ oe=œ p=ƥṕṗｐ q=ｑ r=ŕŗřȑȓɍɽṙṛṝṟｒ s=śŝşšſșȿʂṡṣṥṧṩẛｓ ss=ß st=ﬅﬆ \
t=ţťŧƫƭțȶʈṫṭṯṱẗⱦｔ th=þ u=ùúûüũūŭůűųưǔǖǘǚǜȕȗʉṳṵṷṹṻụủứừửữựｕ v=ʋṽṿｖ w=ŵẁẃẅẇẉẘⱳｗ x=ẋẍｘ y=ýÿŷƴȳɏẏẙỳỵỷỹｙ \
z=źżžƶȥɀʐʑẑẓẕⱬｚ ʒ=ǯ Α=ᾈᾉᾊᾋᾌᾍᾎᾏᾼ Η=ᾘᾙᾚᾛᾜᾝᾞᾟῌ Θ=ϴ Υ=ϒϓϔ Ω=ᾨᾩᾪᾫᾬᾭᾮᾯῼ α=άἀἁἂἃἄἅἆἇὰάᾀᾁᾂᾃᾄᾅᾆᾇᾰᾱᾲᾳᾴᾶᾷ β=ϐ \
ε=έϵἐἑἒἓἔἕὲέ η=ήἠἡἢἣἤἥἦἧὴήᾐᾑᾒᾓᾔᾕᾖᾗῂῃῄῆῇ θ=ϑ ι=ΐίϊἰἱἲἳἴἵἶἷὶίιῐῑῒΐῖῗ κ=ϰ μ=µ ο=όὀὁὂὃὄὅὸό π=ϖ ρ=ϱῤῥ ς=ϲ \
υ=ΰϋύὐὑὒὓὔὕὖὗὺύῠῡῢΰῦῧ φ=ϕ ω=ώὠὡὢὣὤὥὦὧὼώᾠᾡᾢᾣᾤᾥᾦᾧῲῳῴῶῷ а=ӑӓ г=ѓґ е=ѐёӗ ж=ӂӝ з=ӟ и=йѝӣӥ к=ќ о=ӧ у=ўӯӱӳ ч=ӵ ы=ӹ э=ӭ \
і=ї ѵ=ѷ ә=ӛ ө=ӫ ا=آأإٱ ه=ةھۀہۂە و=ؤ ي=ئىی ے=ۓ ゝ=ゞ ア=ぁあァｧｱ イ=ぃいィｨｲ ウ=ぅうゔゥヴｩｳ エ=ぇえェｪｴ \
オ=ぉおォｫｵ カ=かがゕガヵｶ キ=きぎギｷ ク=くぐグｸ ケ=けげゖゲヶｹ コ=こごゴｺ サ=さざザｻ シ=しじジｼ ス=すずズｽ \
セ=せぜゼｾ ソ=そぞゾｿ タ=ただダﾀ チ=ちぢヂﾁ ツ=っつづッヅｯﾂ テ=てでデﾃ ト=とどドﾄ ナ=なﾅ ニ=にﾆ ヌ=ぬﾇ ネ=ねﾈ \
ノ=のﾉ ハ=はばぱバパﾊ ヒ=ひびぴビピﾋ フ=ふぶぷブプﾌ ヘ=へべぺベペﾍ ホ=ほぼぽボポﾎ マ=まﾏ ミ=みﾐ ム=むﾑ メ=めﾒ \
モ=もﾓ ヤ=ゃやャｬﾔ ユ=ゅゆュｭﾕ ヨ=ょよョｮﾖ ラ=らﾗ リ=りﾘ ル=るﾙ レ=れﾚ ロ=ろﾛ ワ=ゎわヮヷﾜ ヰ=ゐヸ ヱ=ゑヹ \
ヲ=をヺｦ ン=んﾝ ー=ｰ";

/// Marks set over, under or through the letter before them: they count as nothing.
fn is_mark(c: u32) -> bool {
    matches!(c, 0x300..=0x36F | 0x483..=0x487 | 0x591..=0x5BD | 0x5BF | 0x5C1 | 0x5C2 | 0x5C4 | 0x5C5 | 0x5C7 | 0x64B..=0x65F | 0x670
        | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0x3099 | 0x309A | 0xFE20..=0xFE2F)
}

struct Table {
    /// Per character below U+10000: where in `to` is what it counts as (0: only as itself).
    at: Vec<u16>,
    to: Vec<String>,
}

static TABLE: LazyLock<Table> = LazyLock::new(|| {
    let mut t = Table { at: vec![0; 1 << 16], to: vec![String::new(); 2] };
    for c in (0..1 << 16).filter(|&c| is_mark(c)) {
        t.at[c as usize] = 1;
    }
    for (to, letters) in SAME.split(' ').filter_map(|w| w.split_once('=')) {
        let i = t.to.len() as u16;
        t.to.extend([to.to_string(), to.to_uppercase()]);
        for c in letters.chars() {
            t.at[c as usize] = i;
            let mut up = c.to_uppercase();
            if let (Some(u), None) = (up.next(), up.next()) {
                if u != c && !u.is_ascii() && t.to[i as usize + 1] != u.to_string() {
                    t.at[u as usize] = i + 1;
                }
            }
        }
    }
    t
});

/// What a character counts as (a mark: nothing at all); None: only as itself.
pub fn same(c: u32) -> Option<&'static str> {
    match TABLE.at.get(c as usize) {
        None | Some(0) => None,
        Some(&i) => Some(&TABLE.to[i as usize]),
    }
}

/// `name` (WTF-8) as it is searched for; None if that is the name itself.
pub fn plain(name: &[u8]) -> Option<Vec<u8>> {
    if name.is_ascii() {
        return None;
    }
    let mut out = Vec::with_capacity(name.len());
    let (mut i, mut changed) = (0, false);
    while i < name.len() {
        let (c, n) = decode(&name[i..]);
        match same(c) {
            Some(s) => {
                out.extend_from_slice(s.as_bytes());
                changed = true;
            }
            None => out.extend_from_slice(&name[i..i + n]),
        }
        i += n;
    }
    changed.then_some(out)
}

/// [`plain`] for text that is typed (what only consists of marks is searched for as it is).
pub fn plain_text(s: &str) -> String {
    plain(s.as_bytes()).filter(|p| !p.is_empty()).and_then(|p| String::from_utf8(p).ok()).unwrap_or_else(|| s.to_string())
}

/// The names with such letters, as they are searched for, in the order of their entries.
#[derive(Default)]
pub struct Plain {
    ids: Vec<u32>,
    /// `\n` name `\n` name ... `\n`, and where the `\n` after each name is.
    names: Vec<u8>,
    ends: Vec<u32>,
}

impl Plain {
    /// Notes entry `e`'s name, if it has such letters. (Entries come in order.)
    pub fn push(&mut self, e: u32, name: &[u8]) {
        if let Some(p) = plain(name) {
            if self.names.is_empty() {
                self.names.push(b'\n');
            }
            self.names.extend_from_slice(&p);
            self.ends.push(self.names.len() as u32);
            self.names.push(b'\n');
            self.ids.push(e);
        }
    }

    /// Those among `names` (each with its `\n`), the names of the entries from `first` on.
    pub fn find(first: u32, names: &[u8]) -> Plain {
        let mut out = Plain::default();
        if !names.is_ascii() {
            for (e, name) in (first..).zip(names.split_inclusive(|&b| b == b'\n')) {
                out.push(e, &name[..name.len() - 1]);
            }
        }
        out
    }

    /// Adds those of other entries, which come `base` after the numbers they have there.
    pub fn append(&mut self, part: &Plain, base: u32) {
        if part.ids.is_empty() {
            return;
        }
        if self.names.is_empty() {
            self.names.push(b'\n');
        }
        let shift = self.names.len() as u32 - 1;
        self.names.extend_from_slice(&part.names[1..]);
        self.ends.extend(part.ends.iter().map(|&o| o + shift));
        self.ids.extend(part.ids.iter().map(|&e| e + base));
    }

    /// The entries, in order.
    pub fn ids(&self) -> &[u32] {
        &self.ids
    }

    /// The `k`th one's name with the `\n` before and after it.
    pub fn hay(&self, k: usize) -> &[u8] {
        let from = if k == 0 { 0 } else { self.ends[k - 1] as usize };
        &self.names[from..=self.ends[k] as usize]
    }

    /// [`Plain::hay`] of entry `e`, if its name has such letters.
    pub fn of(&self, e: u32) -> Option<&[u8]> {
        self.ids.binary_search(&e).ok().map(|k| self.hay(k))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::push_wtf8;

    #[test]
    fn letters_count_as_plain_ones() {
        for (name, want) in [
            ("\u{dc}ber Stra\u{df}e", "Uber Strasse"),
            ("\u{141}\u{f3}d\u{17a}", "Lodz"),
            ("\u{c6}r\u{f8}", "AEro"),
            ("\u{130}stanbul \u{131}s\u{131}", "Istanbul isi"),
            ("e\u{301}t\u{e9}", "ete"),
            ("\u{419}\u{43e}\u{434}", "\u{418}\u{43e}\u{434}"),
            ("\u{30d1}\u{3070}", "\u{30cf}\u{30cf}"),
            ("\u{ff21}\u{ff11}", "A1"),
        ] {
            assert_eq!(plain_text(name), want, "{name}");
        }
        for name in ["plain.txt", "\u{65e5}\u{672c}", "\u{39c}\u{39f}", "\u{ac00}", "\u{1F600}"] {
            assert_eq!(plain(name.as_bytes()), None, "{name}");
        }
        assert_eq!(plain_text("\u{301}"), "\u{301}", "a mark alone is searched for");
        // An unpaired surrogate stays as it is.
        let mut odd = Vec::new();
        push_wtf8(&mut odd, &[0xE9, 0xD83D, 0x62]);
        let mut want = Vec::new();
        push_wtf8(&mut want, &[0x65, 0xD83D, 0x62]);
        assert_eq!(plain(&odd), Some(want));
        // (A name that isn't what it should be, from a damaged file.)
        for bad in [&b"\xC3"[..], b"\xE3\x81", b"\xF0\x9F\x98", b"\x80\xFF"] {
            let _ = plain(bad);
        }
    }

    #[test]
    fn plain_names_by_entry() {
        let mut p = Plain::find(10, "a\n\u{e9}\nb\n\u{fc}x\n".as_bytes());
        p.append(&Plain::find(0, b"none\n"), 20);
        p.append(&Plain::find(1, "\u{e0}\n".as_bytes()), 30);
        p.push(40, "\u{f1}".as_bytes());
        assert_eq!(p.ids(), [11, 13, 31, 40]);
        assert_eq!((0..4).map(|k| p.hay(k)).collect::<Vec<_>>(), [&b"\ne\n"[..], b"\nux\n", b"\na\n", b"\nn\n"]);
        assert_eq!((p.of(31), p.of(12)), (Some(&b"\na\n"[..]), None));
    }
}
