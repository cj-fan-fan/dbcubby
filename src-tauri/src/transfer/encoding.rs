//! Text encodings of imported files: detection and a streaming decoder to UTF-8.
//!
//! A preview looks at the start of the file ([`detect`]): a BOM wins; text that is valid UTF-8
//! is UTF-8; otherwise GB18030 (a superset of GBK and GB2312: CSV files saved by Excel on
//! Chinese Windows) when it decodes without errors; otherwise Windows-1252, which accepts any
//! bytes.
//!
//! Before anything is written the whole file is read once ([`settle`]): that decides the
//! encoding and makes sure every byte can be read in it. A file that can't be read for sure
//! is refused, or the user looks at its text first when it has very little of it; nothing is
//! ever replaced with U+FFFD on the way to a database.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use super::job::Job;
use crate::error::{DbError, DbResult};
use encoding_rs::{
    Encoding, BIG5, EUC_KR, GB18030, GBK, SHIFT_JIS, UTF_16BE, UTF_16LE, UTF_8, WINDOWS_1252,
};

/// Encodings offered in the import wizard: (label, encoding name for the UI).
pub fn choices() -> [(&'static str, &'static str); 8] {
    [
        ("utf-8", "UTF-8"),
        ("gb18030", trs!(TRANSFER_GBK_GB18030_SIMPLIFIED_CHINESE)),
        ("big5", trs!(TRANSFER_BIG5_TRADITIONAL_CHINESE)),
        ("shift_jis", trs!(TRANSFER_SHIFT_JIS_JAPANESE)),
        ("euc-kr", trs!(TRANSFER_EUC_KR_KOREAN)),
        ("utf-16le", "UTF-16 LE"),
        ("utf-16be", "UTF-16 BE"),
        ("windows-1252", "Windows-1252 / Latin-1"),
    ]
}

pub fn by_label(label: &str) -> Option<&'static Encoding> {
    Some(match label.to_ascii_lowercase().as_str() {
        "utf-8" | "utf8" => UTF_8,
        "gb18030" => GB18030,
        "gbk" | "gb2312" => GBK,
        "big5" => BIG5,
        "shift_jis" | "sjis" => SHIFT_JIS,
        "euc-kr" => EUC_KR,
        "utf-16le" => UTF_16LE,
        "utf-16be" => UTF_16BE,
        "windows-1252" | "latin1" | "iso-8859-1" => WINDOWS_1252,
        _ => return None,
    })
}

/// The label of `enc` in [`choices`].
pub fn label_of(enc: &'static Encoding) -> &'static str {
    if enc == UTF_8 {
        "utf-8"
    } else if enc == GB18030 || enc == GBK {
        "gb18030"
    } else if enc == BIG5 {
        "big5"
    } else if enc == SHIFT_JIS {
        "shift_jis"
    } else if enc == EUC_KR {
        "euc-kr"
    } else if enc == UTF_16LE {
        "utf-16le"
    } else if enc == UTF_16BE {
        "utf-16be"
    } else {
        "windows-1252"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Detected {
    pub encoding: &'static Encoding,
    /// The file starts with a byte order mark.
    pub bom: bool,
}

/// The name of `enc` for people (as in [`choices`]).
pub fn name_of(enc: &'static Encoding) -> &'static str {
    let label = label_of(enc);
    choices().into_iter().find(|(l, _)| *l == label).map_or("UTF-8", |(_, n)| n)
}

/// Guesses the encoding of `sample` (the first bytes of a file; it may end in the middle
/// of a character).
pub fn detect(sample: &[u8]) -> Detected {
    if let Some((enc, _)) = Encoding::for_bom(sample) {
        return Detected {
            encoding: enc,
            bom: true,
        };
    }
    if valid_utf8_prefix(sample) {
        return Detected {
            encoding: UTF_8,
            bom: false,
        };
    }
    // Real UTF-8 text with a few bytes that aren't: binary data in a UTF-8 file, never a reason
    // to read all of it as something else.
    let mut look = Look::default();
    look.feed(sample);
    if look.utf8() && !(look.nearly_gbk() && decodes_cleanly(GB18030, sample)) {
        return Detected {
            encoding: UTF_8,
            bom: false,
        };
    }
    if decodes_cleanly(GB18030, sample) {
        return Detected {
            encoding: GB18030,
            bom: false,
        };
    }
    Detected {
        encoding: WINDOWS_1252,
        bom: false,
    }
}

/// No malformed sequence in `sample` (a character cut off at its end is fine).
fn decodes_cleanly(enc: &'static Encoding, sample: &[u8]) -> bool {
    let mut decoder = enc.new_decoder_without_bom_handling();
    let mut out = String::with_capacity(
        decoder
            .max_utf8_buffer_length_without_replacement(sample.len())
            .unwrap_or(0),
    );
    let (result, _) = decoder.decode_to_string_without_replacement(sample, &mut out, false);
    !matches!(result, encoding_rs::DecoderResult::Malformed(_, _))
}

/// UTF-8, allowing an incomplete character at the very end.
fn valid_utf8_prefix(b: &[u8]) -> bool {
    match std::str::from_utf8(b) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none() && b.len() - e.valid_up_to() < 4,
    }
}

/// Decodes `bytes` completely (previews, small files).
pub fn decode_all(enc: &'static Encoding, bytes: &[u8]) -> String {
    enc.decode_with_bom_removal(bytes).0.into_owned()
}

/// Counts the bytes read through it (progress of an import: bytes of the file).
pub struct Counting<R> {
    inner: R,
    pub read: Arc<AtomicU64>,
}

impl<R: Read> Counting<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            read: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// How the encoding of a file was picked before the whole file was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// Nobody looked: the whole file decides.
    Auto,
    /// The preview took it from the start of the file and showed the text in it.
    Seen(&'static Encoding),
    /// The user chose it.
    Chosen(&'static Encoding),
}

impl Pick {
    /// From a request: `label` as sent, `auto` when it came from the preview.
    pub fn of(label: Option<&str>, auto: bool) -> Self {
        match label.and_then(by_label) {
            None => Pick::Auto,
            Some(e) if auto => Pick::Seen(e),
            Some(e) => Pick::Chosen(e),
        }
    }
}

/// Why a file can't be read for sure; `line` is where the first such byte is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// UTF-8 text with bytes in between that aren't (a binary column in a dump).
    Mixed { line: u64 },
    /// Neither UTF-8 nor surely Simplified Chinese.
    Unknown { line: u64 },
    /// Bytes that aren't valid in the encoding that was chosen.
    Invalid { line: u64, encoding: &'static Encoding },
    /// The file ends in the middle of a character.
    Cut { line: u64, encoding: &'static Encoding },
    /// Has too few different characters to be sure of its encoding: somebody should look at
    /// them. Read as `else_as` when nobody is there: UTF-8 when it is valid, GB18030 otherwise.
    Few { else_as: &'static Encoding },
    /// Simplified Chinese in GB18030, with a few places that look like UTF-8 text: they are words
    /// that happen to, or lines from somewhere else. Somebody should look at those; read as
    /// GB18030 when nobody is there.
    /// `times`: how often they are met in all, `line`: where the first byte that isn't UTF-8 is.
    Nearly { odd: [Option<u64>; WORDS], times: u64, rare: bool, line: u64 },
}

/// Words shown to the user at most.
const WORDS: usize = 5;

impl Fault {
    fn error(self, sql: bool) -> DbError {
        let or_binary = |hint: &str| match sql {
            true => format!("{hint}{}", trs!(TRANSFER_ENCODING_HEX_BLOB_TOO)),
            false => hint.to_owned(),
        };
        let (message, hint) = match self {
            Fault::Mixed { line } => (
                tr!(TRANSFER_ENCODING_MIXED, line),
                match sql {
                    true => trs!(TRANSFER_ENCODING_MIXED_SQL_HINT),
                    false => trs!(TRANSFER_ENCODING_MIXED_HINT),
                }
                .to_owned(),
            ),
            Fault::Unknown { line } => (
                tr!(TRANSFER_ENCODING_UNKNOWN, line),
                or_binary(trs!(TRANSFER_ENCODING_CHOOSE_HINT)),
            ),
            Fault::Invalid { line, encoding } => (
                tr!(TRANSFER_ENCODING_INVALID, line, encoding = name_of(encoding)),
                or_binary(trs!(TRANSFER_ENCODING_ANOTHER_HINT)),
            ),
            Fault::Cut { line, encoding } => (
                tr!(TRANSFER_ENCODING_CUT, line, encoding = name_of(encoding)),
                trs!(TRANSFER_ENCODING_CUT_HINT).to_owned(),
            ),
            Fault::Few { .. } => (
                trs!(TRANSFER_ENCODING_FEW).to_owned(),
                trs!(TRANSFER_ENCODING_FEW_HINT).to_owned(),
            ),
            Fault::Nearly { .. } => (
                trs!(TRANSFER_ENCODING_NEARLY).to_owned(),
                trs!(TRANSFER_ENCODING_FEW_HINT).to_owned(),
            ),
        };
        DbError::query(message).with_code("FILE_ENCODING").with_hint(hint)
    }
}

const CHUNK: usize = 1024 * 1024;

/// What the bytes above 0x7F of a file look like, run by run (a run ends at the next ASCII
/// byte), and which characters they would be in GB18030.
#[derive(Default)]
struct Look {
    /// Runs that are UTF-8 text and no Chinese in GBK (see [`Run::reading`]), those that most
    /// likely are, and those that aren't UTF-8.
    text: u64,
    likely: u64,
    invalid: u64,
    /// Runs that are UTF-8 text and not Windows-1252.
    not_western: u64,
    /// Different runs that happen to be valid UTF-8 and that aren't, by hash (the first
    /// [`RUNS`] of each). Runs that can be read both ways are in neither.
    valid_runs: std::collections::HashSet<u64>,
    invalid_runs: std::collections::HashSet<u64>,
    /// The different runs that (most likely) are UTF-8 text, up to one more than [`ODD`]: hash,
    /// where the first one starts, and whether it is text for certain.
    odd: Vec<(u64, u64, bool)>,
    /// All runs met.
    runs: u64,
    /// Bytes looked at before this piece, and where the run starts.
    at: u64,
    start: u64,
    run: Run,
    gb: Pairs,
}

/// What a run of bytes above 0x7F says about the encoding of its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// UTF-8 text with a character of three or four bytes, not Chinese in GBK.
    Text,
    /// The same, but a name of rare characters in GBK looks like this too.
    Likely,
    /// Characters of two bytes only: valid UTF-8, easily two letters of something else.
    Valid,
    Invalid,
    /// Valid UTF-8 and Chinese in GBK alike ("虔敬", "穹顶"): says nothing.
    Both,
}

/// Different runs kept of a file: those that are valid UTF-8, and those that aren't.
const RUNS: usize = 10_000;
const INVALID_RUNS: usize = 1000 * ODD + 1;

/// Different runs that look like UTF-8 text in a file that still may be all GBK.
const ODD: usize = 20;

/// One run of bytes above 0x7F, checked as UTF-8.
#[derive(Default)]
struct Run {
    open: bool,
    bad: bool,
    long: bool,
    /// A character of plane 4 and up: nobody writes those.
    far: bool,
    /// Every character of three bytes would be an accented letter and two signs that follow one
    /// in Windows-1252 ("é\u{A0}»" in French).
    signs: bool,
    /// Continuation bytes still to come, and what the next one may be.
    need: u8,
    low: u8,
    high: u8,
    hash: u64,
    /// The same bytes read as GBK, two by two: pairs so far, those that are characters of
    /// GB2312, and whether some pair is none at all.
    pairs: u32,
    common: u32,
    unpaired: bool,
    lead: Option<u8>,
}

/// The two-byte characters of a GBK / GB18030 file.
struct Pairs {
    /// How often each was met, by lead byte * 256 + trail byte.
    seen: Box<[u32]>,
    lead: Option<u8>,
    /// Bytes of a four-byte character still to skip.
    skip: u8,
}

impl Run {
    fn add(&mut self, b: u8) {
        self.open = true;
        self.hash = (self.hash ^ u64::from(b)).wrapping_add(1).wrapping_mul(0x0100_0000_01b3);
        match self.lead.take() {
            None => self.lead = Some(b),
            Some(lead) => {
                self.pairs += 1;
                self.unpaired |= lead == 0x80 || lead == 0xFF || b == 0xFF;
                self.common += u32::from(written(lead, b));
            }
        }
        if self.bad {
            return;
        }
        if self.need > 0 {
            if b < self.low || b > self.high {
                self.bad = true;
                return;
            }
            self.need -= 1;
            // (The quotes, dashes, spaces and the ellipsis.)
            self.signs &= matches!(b, 0x82 | 0x84 | 0x85 | 0x8B | 0x91..=0x97 | 0x99 | 0x9B | 0xA0 | 0xAB | 0xAE | 0xB0 | 0xBB);
            (self.low, self.high) = (0x80, 0xBF);
            return;
        }
        (self.need, self.low, self.high) = match b {
            0xC2..=0xDF => (1, 0x80, 0xBF),
            0xE0 => (2, 0xA0, 0xBF),
            0xED => (2, 0x80, 0x9F),
            0xE1..=0xEF => (2, 0x80, 0xBF),
            0xF0 => (3, 0x90, 0xBF),
            0xF1..=0xF3 => (3, 0x80, 0xBF),
            0xF4 => (3, 0x80, 0x8F),
            _ => {
                self.bad = true;
                return;
            }
        };
        // (The first character: so far all of them are.)
        self.signs = (self.signs || !self.long) && self.need == 2;
        self.long |= self.need >= 2;
        self.far |= b > 0xF0;
    }

    /// What the run is, followed by the byte `next`.
    ///
    /// Chinese characters of GBK happen to be valid UTF-8 now and then, and in a large file some
    /// always are. So a run counts as UTF-8 text only when GBK doesn't make Chinese of it: a byte
    /// is left over, or nearly all characters are ones hardly anybody writes (read as GBK, UTF-8
    /// text gives those). A rare character in a name ("臧金喆", "臧可玥", whose last byte is an
    /// ASCII letter) is no such sign, and two in one name are a weak one.
    fn reading(&self, next: Option<u8>) -> Reading {
        if self.bad || self.need > 0 {
            return Reading::Invalid;
        }
        if !self.long {
            return Reading::Valid;
        }
        if self.far {
            return Reading::Both;
        }
        // The second byte of a GBK character may be an ASCII one, of GB18030 a digit.
        let (pairs, whole) = match self.lead {
            None => (self.pairs, true),
            Some(_) => (self.pairs + 1, next.is_some_and(|b| matches!(b, 0x30..=0x39 | 0x40..=0x7E))),
        };
        if !whole || self.unpaired || self.common * 3 < pairs {
            Reading::Text
        } else if self.common * 2 < pairs {
            Reading::Likely
        } else {
            Reading::Both
        }
    }
}

/// A character Chinese is commonly written with: the hanzi and the punctuation of GB2312.
fn written(lead: u8, trail: u8) -> bool {
    trail >= 0xA1 && matches!(lead, 0xA1 | 0xA3 | 0xB0..=0xF7)
}

impl Default for Pairs {
    fn default() -> Self {
        Self {
            seen: vec![0; 0x1_0000].into_boxed_slice(),
            lead: None,
            skip: 0,
        }
    }
}

impl Pairs {
    fn add(&mut self, b: u8) {
        if self.skip > 0 {
            self.skip -= 1;
        } else if let Some(lead) = self.lead.take() {
            match b {
                0x30..=0x39 => self.skip = 2,
                _ => {
                    let n = &mut self.seen[usize::from(lead) << 8 | usize::from(b)];
                    *n = n.saturating_add(1);
                }
            }
        } else if b > 0x80 {
            self.lead = Some(b);
        }
    }

    /// Whether the characters are those of Simplified Chinese text. GB18030 gives nearly every
    /// pair of bytes a meaning, so files in Big5, EUC-KR or EUC-JP decode without an error too;
    /// what differs is which characters come out. Each character counts once: a column of "male"
    /// / "female" repeated a million times says nothing more than the two characters.
    fn simplified(&self) -> Chinese {
        let share = |f: &dyn Fn(u8, u8) -> bool| {
            let met = self.seen.iter().enumerate().filter(|(i, n)| **n > 0 && f((i >> 8) as u8, (i & 0xFF) as u8));
            met.fold((0u64, 0u64), |(kinds, all), (_, n)| (kinds + 1, all + u64::from(*n)))
        };
        let (kinds, all) = share(&|_, _| true);
        // GB2312, the characters Simplified Chinese is written with (half of Big5 is outside).
        // By kind or by number: the longer the text, the more rare ones it has met, each once or
        // twice.
        let common = share(&|a, b| (0xA1..=0xF7).contains(&a) && b >= 0xA1);
        if kinds == 0 || common.0 * 10 < kinds * 9 && common.1 * 100 < all * 97 {
            return Chinese::No;
        }
        if kinds < 20 {
            return Chinese::Maybe;
        }
        // Korean syllables all have lower lead bytes; Japanese text has kana: many of them by
        // kind in a short text, by number in a long one.
        let high = share(&|a, b| (0xC9..=0xF7).contains(&a) && b >= 0xA1).0;
        let kana = share(&|a, _| a == 0xA4 || a == 0xA5);
        if high * 10 < kinds || kana.0 * 10 > kinds || kana.1 * 10 > all {
            return Chinese::No;
        }
        // A list of Japanese names has no kana. One Chinese character in five is from here on
        // (pinyin x to z, then the less common ones), of the kanji hardly any.
        match share(&|a, b| (0xD0..=0xF7).contains(&a) && b >= 0xA1).0 * 10 >= kinds {
            true => Chinese::Yes,
            false => Chinese::Maybe,
        }
    }
}

/// See [`Pairs::simplified`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Chinese {
    Yes,
    /// Too few different characters to say, or kanji without any kana.
    Maybe,
    No,
}

impl Look {
    fn feed(&mut self, bytes: &[u8]) {
        for (i, &b) in bytes.iter().enumerate() {
            if b >= 0x80 {
                if !self.run.open {
                    self.start = self.at + i as u64;
                }
                self.run.add(b);
            } else if self.run.open {
                self.end_run(Some(b));
            }
            if b >= 0x80 || self.gb.lead.is_some() || self.gb.skip > 0 {
                self.gb.add(b);
            }
        }
        self.at += bytes.len() as u64;
    }

    fn end_run(&mut self, next: Option<u8>) {
        let run = std::mem::take(&mut self.run);
        if !run.open {
            return;
        }
        let reading = run.reading(next);
        self.runs += 1;
        let valid = reading != Reading::Invalid;
        self.not_western += u64::from(valid && run.long && !run.far && !run.signs);
        let (runs, most) = match reading {
            Reading::Text | Reading::Likely => {
                let sure = reading == Reading::Text;
                *(if sure { &mut self.text } else { &mut self.likely }) += 1;
                if self.odd.len() <= ODD && !self.odd.iter().any(|(h, ..)| *h == run.hash) {
                    self.odd.push((run.hash, self.start, sure));
                }
                return;
            }
            Reading::Both => return,
            Reading::Valid => (&mut self.valid_runs, RUNS),
            Reading::Invalid => {
                self.invalid += 1;
                (&mut self.invalid_runs, INVALID_RUNS)
            }
        };
        if runs.len() < most {
            runs.insert(run.hash);
        }
    }

    /// There is UTF-8 text in the file, whatever else is. Among a thousand names in GBK one may
    /// look like it.
    fn utf8(&self) -> bool {
        self.text > 0 || self.likely * 1000 > self.invalid
    }

    /// Not a UTF-8 file in which a few bytes are wrong. Counted by different runs, as a word
    /// repeated often says no more than once: a column of "male" / "female" in GBK has one
    /// value that happens to be valid UTF-8 and one that isn't.
    fn other_than_utf8(&self) -> bool {
        !self.utf8() && self.mostly_invalid()
    }

    fn mostly_invalid(&self) -> bool {
        self.valid_runs.len() < RUNS && self.invalid_runs.len() >= self.valid_runs.len()
    }

    /// Simplified Chinese in which a few runs look like UTF-8 text: in a very large file some
    /// always do. Binary data is never Simplified Chinese. (It still has to be valid GB18030.)
    fn nearly_gbk(&self) -> bool {
        let all = self.valid_runs.len() + self.invalid_runs.len() + self.odd.len();
        self.odd.len() <= ODD && self.odd.len() * 1000 < all && self.mostly_invalid() && self.gb.simplified() == Chinese::Yes
    }

    /// Where those runs are, the surest first; and whether they are met rarely too (repeated
    /// lines of UTF-8 are a few different runs, but many places): only then is the file read as
    /// GB18030 when nobody looks.
    fn nearly(&self, line: u64) -> Fault {
        let of = |sure: bool| self.odd.iter().filter(move |(_, _, s)| *s == sure).map(|(_, at, _)| *at);
        let mut places = of(true).chain(of(false));
        let times = self.text + self.likely;
        let rare = times <= ODD as u64 && times * 1000 < self.runs;
        Fault::Nearly { odd: std::array::from_fn(|_| places.next()), times, rare, line }
    }

    /// Looks at a whole input.
    fn at(open: Open<'_>, step: &mut dyn FnMut(u64) -> DbResult<()>) -> DbResult<Self> {
        let mut look = Look::default();
        pieces(open()?, &mut |b| {
            step(b.len() as u64)?;
            look.feed(b);
            Ok(true)
        })?;
        Ok(look)
    }
}

/// A valid UTF-8 file that may be something else: all it has besides ASCII is a few characters of
/// two bytes that are Chinese, Japanese or Korean ones just as well. ("女" in GBK is "Ů" in
/// UTF-8, "年" in EUC-JP is "ǯ".)
#[derive(Default)]
struct Narrow {
    /// UTF-8 for certain.
    sure: bool,
    kinds: std::collections::HashSet<(u8, u8)>,
    lead: Option<u8>,
    /// The byte before is an ASCII letter, or ended a letter of Latin Extended.
    after_ascii: bool,
    after_latin: bool,
}

impl Narrow {
    fn feed(&mut self, bytes: &[u8]) {
        if self.sure || bytes.is_empty() {
            return;
        }
        if !self.after_latin && bytes.is_ascii() {
            self.after_ascii = bytes[bytes.len() - 1].is_ascii_alphabetic();
            return;
        }
        for &b in bytes {
            if let Some(lead) = self.lead.take() {
                self.kinds.insert((lead, b));
                self.after_latin = lead <= 0xC6;
                self.after_ascii = false;
                self.sure |= b < 0xA1 || self.kinds.len() >= 20;
            } else if b < 0x80 {
                let letter = b.is_ascii_alphabetic();
                self.sure |= self.after_latin && letter;
                (self.after_ascii, self.after_latin) = (letter, false);
            } else {
                // Accents and signs of Western languages (é, ·, £); more than two bytes; a
                // letter in the middle of a Latin word.
                self.sure |= !(0xC4..=0xDF).contains(&b) || (b <= 0xC6 && self.after_ascii);
                self.lead = Some(b);
            }
            if self.sure {
                return;
            }
        }
    }

    fn doubtful(&self) -> bool {
        !self.sure && !self.kinds.is_empty()
    }
}

/// A character that can't be read, met by [`Strict`].
struct Malformed {
    line: u64,
    /// At the very end of the input: a character that was cut off.
    cut: bool,
}

/// Decodes bytes piece by piece and stops at the first one that isn't valid.
struct Strict {
    decoder: encoding_rs::Decoder,
    line: u64,
}

impl Strict {
    fn new(encoding: &'static Encoding) -> Self {
        Self {
            decoder: encoding.new_decoder_with_bom_removal(),
            line: 1,
        }
    }

    /// Replaces `out` with the text of `bytes` (up to the byte that isn't valid).
    fn decode(&mut self, bytes: &[u8], last: bool, out: &mut String) -> Result<(), Malformed> {
        out.clear();
        out.reserve(self.decoder.max_utf8_buffer_length_without_replacement(bytes.len()).unwrap_or(bytes.len() * 4 + 16));
        let (result, read) = self.decoder.decode_to_string_without_replacement(bytes, out, last);
        self.line += out.bytes().filter(|b| *b == b'\n').count() as u64;
        match result {
            encoding_rs::DecoderResult::InputEmpty => Ok(()),
            // (The buffer is large enough for everything: never reported as full.)
            _ => Err(Malformed {
                line: self.line,
                cut: last && read == bytes.len(),
            }),
        }
    }
}

/// Reads all of `r` in pieces; `f` returns whether to go on.
fn pieces(mut r: impl Read, f: &mut dyn FnMut(&[u8]) -> DbResult<bool>) -> DbResult<()> {
    let mut buf = vec![0u8; CHUNK];
    loop {
        match r.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                if !f(&buf[..n])? {
                    return Ok(());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(DbError::query(tr!(TRANSFER_COULDNT_READ_FILE_E, e))),
        }
    }
}

type Open<'a> = &'a dyn Fn() -> DbResult<Box<dyn Read>>;

/// The whole input can be read in `enc`; otherwise where it can't.
fn check(open: Open<'_>, enc: &'static Encoding, step: &mut dyn FnMut(u64) -> DbResult<()>) -> DbResult<Result<(), Malformed>> {
    check_too(open, enc, step, &mut |_| {})
}

/// [`check`]; `also` gets the bytes too.
fn check_too(
    open: Open<'_>,
    enc: &'static Encoding,
    step: &mut dyn FnMut(u64) -> DbResult<()>,
    also: &mut dyn FnMut(&[u8]),
) -> DbResult<Result<(), Malformed>> {
    let mut strict = Strict::new(enc);
    let mut out = String::new();
    let mut bad = None;
    pieces(open()?, &mut |b| {
        step(b.len() as u64)?;
        also(b);
        bad = strict.decode(b, false, &mut out).err();
        Ok(bad.is_none())
    })?;
    if bad.is_none() {
        bad = strict.decode(&[], true, &mut out).err();
    }
    Ok(bad.map_or(Ok(()), Err))
}

/// Decides the encoding of a whole input. See [`settle`].
fn decide(
    open: Open<'_>,
    pick: Pick,
    step: &mut dyn FnMut(u64) -> DbResult<()>,
) -> DbResult<Result<&'static Encoding, Fault>> {
    let mut head = Vec::with_capacity(64 * 1024);
    open()?
        .take(64 * 1024)
        .read_to_end(&mut head)
        .map_err(|e| DbError::query(tr!(TRANSFER_COULDNT_READ_FILE_E, e)))?;
    let chosen = match pick {
        Pick::Chosen(e) => Some(e),
        _ => Encoding::for_bom(&head).map(|(e, _)| e),
    };
    if let Some(enc) = chosen {
        let Err(bad) = check(open, enc, step)? else {
            return Ok(Ok(enc));
        };
        let line = bad.line;
        if bad.cut {
            return Ok(Err(Fault::Cut { line, encoding: enc }));
        }
        if enc == UTF_8 {
            let mut look = Look::at(open, step)?;
            look.end_run(None);
            // (With a BOM the file says it is UTF-8.)
            if look.utf8() || !matches!(pick, Pick::Chosen(_)) {
                return Ok(Err(Fault::Mixed { line }));
            }
        }
        return Ok(Err(Fault::Invalid { line, encoding: enc }));
    }
    if let Pick::Seen(enc) = pick {
        // The text of the preview was in this encoding, not only letters every encoding has.
        if enc != UTF_8 && !head.is_ascii() && check(open, enc, step)?.is_ok() {
            // Unless UTF-8 text follows further down, however little (binary data came first).
            let mut all = Look::at(open, step)?;
            all.end_run(None);
            let found = match enc == WINDOWS_1252 {
                true => all.not_western > 0,
                false => all.utf8(),
            };
            if found {
                if let Err(bad) = check(open, UTF_8, step)? {
                    return Ok(Err(match enc == GB18030 && all.nearly_gbk() {
                        true => all.nearly(bad.line),
                        false => Fault::Mixed { line: bad.line },
                    }));
                }
            }
            return Ok(Ok(enc));
        }
    }
    let mut narrow = Narrow::default();
    let Err(bad) = check_too(open, UTF_8, step, &mut |b| narrow.feed(b))? else {
        return Ok(match pick == Pick::Auto && narrow.doubtful() {
            true => Err(Fault::Few { else_as: UTF_8 }),
            false => Ok(UTF_8),
        });
    };
    let line = bad.line;
    let mut look = Look::at(open, step)?;
    if bad.cut && look.run.long {
        return Ok(Err(Fault::Cut { line, encoding: UTF_8 }));
    }
    look.end_run(None);
    if look.utf8() {
        if !bad.cut && look.nearly_gbk() && check(open, GB18030, step)?.is_ok() {
            return Ok(Err(look.nearly(line)));
        }
        return Ok(Err(match bad.cut {
            true => Fault::Cut { line, encoding: UTF_8 },
            false => Fault::Mixed { line },
        }));
    }
    let chinese = look.gb.simplified();
    if look.other_than_utf8() && chinese != Chinese::No {
        match check(open, GB18030, step)? {
            Ok(()) if chinese == Chinese::Maybe => return Ok(Err(Fault::Few { else_as: GB18030 })),
            Ok(()) => return Ok(Ok(GB18030)),
            Err(m) if m.cut => return Ok(Err(Fault::Cut { line: m.line, encoding: GB18030 })),
            Err(_) => {}
        }
    }
    Ok(Err(Fault::Unknown { line }))
}

/// Decides in which encoding the file is read, and makes sure all of it can be: to be called
/// before anything is written. Reads the whole file (from once, for UTF-8, to a few times).
///
/// A BOM wins, then valid UTF-8, then what the preview showed, then GB18030 when the file is
/// Simplified Chinese beyond doubt. Everything else is refused: the user chooses. `sql`: the
/// file is an SQL script (the advice differs).
///
/// A file that has only a few different characters can be read in more than one way ("완료" in
/// Korean is "肯丰" in GBK). When nobody is there to `ask` the likelier one is taken; otherwise
/// it is the error `FILE_ENCODING_CONFIRM` with some of its text as GBK (`data.samples`; also as
/// UTF-8 in `data.utf8` when it is valid UTF-8), and the user starts again with an encoding.
/// The same for a file that is GBK but for a few places that look like UTF-8: `data.samples` are
/// those places (`data.nearly`).
pub async fn settle(path: &Path, pick: Pick, sql: bool, ask: bool, job: &Arc<Job>) -> DbResult<&'static Encoding> {
    let (file, job) = (path.to_owned(), job.clone());
    crate::i18n::spawn_blocking(move || {
        let open = || -> DbResult<Box<dyn Read>> {
            let f = File::open(&file).map_err(|e| DbError::query(tr!(TRANSFER_CANT_OPEN_PATH_E, path = file.display(), e)))?;
            Ok(Box::new(f))
        };
        let mut stage = String::new();
        job.update(true, |p| stage = std::mem::replace(&mut p.stage, trs!(TRANSFER_CHECKING_FILE).into()));
        let mut decided = decide(&open, pick, &mut |_| job.check());
        let mut data = None;
        if let Ok(Err(Fault::Nearly { odd, times, rare, line })) = decided {
            if ask {
                let words = places(&open, &odd, &mut |_| job.check());
                data = Some(words.map(|w| serde_json::json!({ "samples": w, "nearly": true, "times": times })));
            } else if rare {
                decided = Ok(Ok(GB18030));
            } else {
                decided = Ok(Err(Fault::Mixed { line }));
            }
        } else if let Ok(Err(Fault::Few { else_as })) = decided {
            if ask {
                let read = |enc| samples(&open, enc, &mut |_| job.check());
                let utf8 = (else_as == UTF_8).then(|| read(UTF_8)).transpose();
                data = Some(read(GB18030).and_then(|gbk| Ok(serde_json::json!({ "samples": gbk, "utf8": utf8? }))));
            } else {
                decided = Ok(Ok(else_as));
            }
        }
        job.update(true, |p| p.stage = stage);
        let mut e = match decided? {
            Ok(enc) => return Ok(enc),
            Err(f) => f.error(sql),
        };
        if let Some(data) = data {
            e = e.with_code("FILE_ENCODING_CONFIRM");
            e.data = Some(Box::new(data?));
        }
        Err(e)
    })
    .await?
}

/// The most characters of a word that are shown.
const LONG: usize = 20;

/// The words at the bytes `odd` of the input, read as GB18030.
fn places(open: Open<'_>, odd: &[Option<u64>], step: &mut dyn FnMut(u64) -> DbResult<()>) -> DbResult<Vec<String>> {
    const BEFORE: u64 = 64;
    const AFTER: u64 = 4 * LONG as u64;
    let mut found: Vec<(u64, Vec<u8>, Vec<u8>)> = odd.iter().flatten().map(|at| (*at, Vec::new(), Vec::new())).collect();
    let mut pos = 0u64;
    pieces(open()?, &mut |b| {
        step(b.len() as u64)?;
        let part = |from: u64, to: u64| {
            let within = |p: u64| p.saturating_sub(pos).min(b.len() as u64) as usize;
            &b[within(from)..within(to)]
        };
        for (at, before, after) in &mut found {
            before.extend(part(at.saturating_sub(BEFORE), *at));
            after.extend(part(*at, *at + AFTER));
        }
        pos += b.len() as u64;
        Ok(found.iter().any(|(at, ..)| *at + AFTER > pos))
    })?;
    let mut words: Vec<String> = Vec::new();
    for (_, before, after) in &found {
        // No character has a byte below 0x30, so one always starts after such a byte.
        let start = before.iter().rposition(|b| *b < 0x30).map_or(before.len(), |i| i + 1);
        let end = after.iter().position(|b| *b < 0x30).unwrap_or(after.len());
        let apart = |c: char| c.is_ascii() && !c.is_ascii_alphanumeric();
        let before = GB18030.decode_without_bom_handling(&before[start..]).0;
        let before: Vec<char> = before.chars().rev().take_while(|c| !apart(*c)).take(LONG / 2).collect();
        let after = GB18030.decode_without_bom_handling(&after[..end]).0;
        let word: String = before.into_iter().rev().chain(after.chars().take_while(|c| !apart(*c))).take(LONG).collect();
        if !word.is_empty() && !words.contains(&word) {
            words.push(word);
        }
    }
    Ok(words)
}

/// The first different words of the input with other than ASCII characters, read in `enc`.
fn samples(open: Open<'_>, enc: &'static Encoding, step: &mut dyn FnMut(u64) -> DbResult<()>) -> DbResult<Vec<String>> {
    let mut strict = Strict::new(enc);
    let mut text = String::new();
    let mut words: Vec<String> = Vec::new();
    // The word being read: the ASCII letters just before it say what it is ("Informa珲es").
    let mut word: std::collections::VecDeque<char> = Default::default();
    let mut other = false;
    let mut end = |word: &mut std::collections::VecDeque<char>, other: &mut bool| {
        let w: String = word.drain(..).collect();
        if std::mem::take(other) && !words.contains(&w) {
            words.push(w);
        }
        words.len() < WORDS
    };
    let mut more = true;
    pieces(open()?, &mut |b| {
        step(b.len() as u64)?;
        let bad = strict.decode(b, false, &mut text).is_err();
        for c in text.chars() {
            if c.is_ascii() && !c.is_ascii_alphanumeric() {
                more = end(&mut word, &mut other);
                if !more {
                    break;
                }
                continue;
            }
            if word.len() >= LONG {
                if other {
                    continue;
                }
                word.pop_front();
            }
            if !c.is_ascii() && !other {
                other = true;
                while word.len() > LONG / 2 {
                    word.pop_front();
                }
            }
            word.push_back(c);
        }
        Ok(more && !bad)
    })?;
    if more {
        end(&mut word, &mut other);
    }
    Ok(words)
}

/// [`settle`] for a script in memory; a guess when it would be refused (only for showing it).
pub fn of_bytes(bytes: &[u8]) -> &'static Encoding {
    let copy: Arc<[u8]> = bytes.into();
    let open = || -> DbResult<Box<dyn Read>> { Ok(Box::new(io::Cursor::new(copy.clone()))) };
    match decide(&open, Pick::Auto, &mut |_| Ok(())) {
        Ok(Ok(enc)) => enc,
        Ok(Err(Fault::Few { else_as })) => else_as,
        Ok(Err(Fault::Nearly { .. })) => GB18030,
        _ => detect(&bytes[..bytes.len().min(64 * 1024)]).encoding,
    }
}

/// The line of a summary that names the encoding a file was read in; none for UTF-8.
pub fn note(enc: &'static Encoding) -> Option<String> {
    (enc != UTF_8).then(|| tr!(TRANSFER_READ_AS_ENCODING, encoding = name_of(enc)))
}

/// Reads `inner` in `encoding` and yields UTF-8 (a BOM of that encoding is dropped). A byte
/// that is invalid in the encoding is an error; [`DecodeReader::lenient`] gives U+FFFD for it.
pub struct DecodeReader<R> {
    inner: R,
    encoding: &'static Encoding,
    /// `None`: lenient.
    strict: Option<Strict>,
    decoder: encoding_rs::Decoder,
    raw: Vec<u8>,
    out: String,
    pos: usize,
    eof: bool,
    bad: Option<u64>,
}

impl<R: Read> DecodeReader<R> {
    pub fn new(inner: R, encoding: &'static Encoding) -> Self {
        Self {
            strict: Some(Strict::new(encoding)),
            ..Self::lenient(inner, encoding)
        }
    }

    /// For previews only: text that is shown, never written.
    pub fn lenient(inner: R, encoding: &'static Encoding) -> Self {
        Self {
            inner,
            encoding,
            strict: None,
            decoder: encoding.new_decoder_with_bom_removal(),
            raw: vec![0; 64 * 1024],
            out: String::new(),
            pos: 0,
            eof: false,
            bad: None,
        }
    }
}

impl<R: Read> Read for DecodeReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.out.len() {
            if let Some(line) = self.bad {
                let text = tr!(TRANSFER_ENCODING_CHANGED, line, encoding = name_of(self.encoding));
                return Err(io::Error::new(io::ErrorKind::InvalidData, text));
            }
            if self.eof {
                return Ok(0);
            }
            let n = self.inner.read(&mut self.raw)?;
            let last = n == 0;
            self.out.clear();
            self.pos = 0;
            match &mut self.strict {
                // The text before the byte goes out first, then the error.
                Some(s) => self.bad = s.decode(&self.raw[..n], last, &mut self.out).err().map(|m| m.line),
                None => {
                    let need = self.decoder.max_utf8_buffer_length(n).unwrap_or(n * 4 + 16);
                    self.out.reserve(need);
                    let _ = self.decoder.decode_to_string(&self.raw[..n], &mut self.out, last);
                }
            }
            if last {
                self.eof = true;
            }
        }
        let avail = &self.out.as_bytes()[self.pos..];
        let n = avail.len().min(buf.len());
        buf[..n].copy_from_slice(&avail[..n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_and_bom() {
        assert_eq!(detect("id,名字\n1,张三\n".as_bytes()).encoding, UTF_8);
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice("名字".as_bytes());
        let d = detect(&bom);
        assert_eq!(d.encoding, UTF_8);
        assert!(d.bom);
        // A sample cut in the middle of a character is still UTF-8.
        let s = "价格".as_bytes();
        assert_eq!(detect(&s[..4]).encoding, UTF_8);
    }

    #[test]
    fn gbk_from_chinese_excel() {
        // "编号,姓名,城市\n1,张三,北京\n" as Excel on Chinese Windows saves it.
        let (bytes, _, _) = GBK.encode("编号,姓名,城市\r\n1,张三,北京\r\n2,李四,上海\r\n");
        let d = detect(&bytes);
        assert_eq!(d.encoding, GB18030);
        assert!(!d.bom);
        assert_eq!(label_of(d.encoding), "gb18030");
        let text = decode_all(d.encoding, &bytes);
        assert!(text.starts_with("编号,姓名,城市"));
        // Streaming decode gives the same text, whatever the chunking.
        let mut r = DecodeReader::new(&bytes[..], d.encoding);
        let mut s = String::new();
        r.read_to_string(&mut s).unwrap();
        assert_eq!(s, text);
    }

    #[test]
    fn utf16_with_bom() {
        let mut bytes = vec![0xFF, 0xFE];
        for u in "a,中\n".encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        let d = detect(&bytes);
        assert_eq!(d.encoding, UTF_16LE);
        let mut s = String::new();
        DecodeReader::new(&bytes[..], d.encoding)
            .read_to_string(&mut s)
            .unwrap();
        assert_eq!(s, "a,中\n");
    }

    fn whole(bytes: &[u8], pick: Pick) -> Result<&'static Encoding, Fault> {
        let copy: Arc<[u8]> = bytes.into();
        let open = || -> DbResult<Box<dyn Read>> { Ok(Box::new(io::Cursor::new(copy.clone()))) };
        decide(&open, pick, &mut |_| Ok(())).unwrap()
    }

    /// The whole file: what it is read in, or why it isn't.
    #[test]
    fn the_whole_file_decides() {
        let g = |s: &str| GB18030.encode(s).0.into_owned();
        // Characters on and beyond the edge of a piece, wherever they fall.
        for shift in 0..4 {
            let pad = vec![b'a'; CHUNK - shift];
            assert_eq!(whole(&[&pad[..], "数据😀é\n".as_bytes()].concat(), Pick::Auto), Ok(UTF_8));
            assert_eq!(whole(&[&pad[..], &g(ZH)].concat(), Pick::Auto), Ok(GB18030));
            let bad = [&pad[..], "\n数据\n".as_bytes(), &[0xFF]].concat();
            assert_eq!(whole(&bad, Pick::Auto), Err(Fault::Mixed { line: 3 }));
        }
        assert_eq!(whole(b"", Pick::Auto), Ok(UTF_8));
        // A BOM wins and has to be right.
        let utf16: Vec<u8> = [0xFEFFu16, 0x4E2D, 0x000A].iter().flat_map(|u| u.to_le_bytes()).collect();
        assert_eq!(whole(&utf16, Pick::Auto), Ok(UTF_16LE));
        assert_eq!(whole(&utf16[..5], Pick::Auto), Err(Fault::Cut { line: 1, encoding: UTF_16LE }));
        assert_eq!(whole(b"\xEF\xBB\xBFabc\n\xFFx", Pick::Auto), Err(Fault::Mixed { line: 2 }));
        assert_eq!(whole(&g("男\n女"), Pick::Auto), Err(Fault::Few { else_as: GB18030 }));
        // Japanese has kana, Korean only low lead bytes; UTF-8 words and a stray byte.
        let ja = encoding_rs::EUC_JP.encode("データベースの接続設定が変更されました。更新してからもう一度お試しください。").0;
        assert_eq!(whole(&ja, Pick::Auto), Err(Fault::Unknown { line: 1 }));
        assert_eq!(whole(&[&"é è ç ê\n".as_bytes().repeat(50)[..], &[0xE9, 0xE1]].concat(), Pick::Auto), Err(Fault::Unknown { line: 51 }));
        // A character cut off at the end.
        assert_eq!(whole(&"中文".as_bytes()[..5], Pick::Auto), Err(Fault::Cut { line: 1, encoding: UTF_8 }));
        let cut = g("北京\n上海");
        assert_eq!(whole(&cut[..cut.len() - 1], Pick::Auto), Err(Fault::Cut { line: 2, encoding: GB18030 }));
        // The user's choice.
        assert_eq!(whole(&g("北京"), Pick::Chosen(BIG5)), Ok(BIG5));
        assert_eq!(whole(&g("北京"), Pick::Chosen(UTF_8)), Err(Fault::Invalid { line: 1, encoding: UTF_8 }));
        // The preview's: only when there was something to see, and it holds to the end.
        assert_eq!(whole(b"caf\xE9 \xE0 la", Pick::Seen(WINDOWS_1252)), Ok(WINDOWS_1252));
        let late = [&vec![b'a'; 70_000][..], &g(ZH)].concat();
        assert_eq!(whole(&late, Pick::Seen(UTF_8)), Ok(GB18030));
    }

    /// Simplified Chinese with enough different characters to be sure of it.
    const ZH: &str = "订单 😀 已经从上海仓库发货，收货人是王小明，请在三天内确认地址和电话\n";

    /// Numbers that are the same each time.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as usize % n
        }
        fn one(&mut self, s: &str) -> char {
            let c: Vec<char> = s.chars().collect();
            c[self.below(c.len())]
        }
        /// A character of the first level of GB2312 (the common ones).
        fn hanzi(&mut self) -> char {
            loop {
                let pair = [0xB0 + self.below(40) as u8, 0xA1 + self.below(94) as u8];
                let (s, _, bad) = GBK.decode(&pair);
                if !bad {
                    return s.chars().next().unwrap();
                }
            }
        }
    }

    /// Words and names of GBK that are valid UTF-8 too are in every large file; they don't make
    /// it one. Among them names with characters GB2312 doesn't have.
    #[test]
    fn a_large_chinese_file_is_chinese() {
        let mut d = Dice(88_172_645_463_325_252);
        let mut text = String::from("编号,姓名,备注\n虔敬,穹顶,癔病,鸩毒,皓发,癞病,谢鸪\n臧可玥,臧金喆,岑恒堃,李镕,王㛃\n");
        for i in 0..20_000 {
            let mut name = String::from(d.one("王李张刘陈杨黄赵吴周徐孙马朱胡臧岑璩胥虔鸠"));
            for _ in 0..2 {
                name.push(if d.below(5) == 0 { d.one("喆镕堃㛃玥珺昇頔翀祎燊淼犇赟媗瑀祺旻") } else { d.hanzi() });
            }
            let note: String = (0..5).map(|_| d.hanzi()).collect();
            text.push_str(&format!("{i},{name},{note}{name}\n"));
        }
        let bytes = GB18030.encode(&text).0;
        assert_eq!(whole(&bytes, Pick::Auto), Ok(GB18030));
        assert_eq!(whole(&bytes, Pick::Seen(GB18030)), Ok(GB18030));
        assert_eq!(detect(&bytes[..65_536]).encoding, GB18030);
    }

    /// However little of a file is UTF-8 text and however much of it binary: it is never read as
    /// something else, also when the preview took the binary part for Windows-1252.
    /// The characters outside GB2312 as a dictionary's words have them, used as often as people
    /// use them: one in 220, but each time another one.
    #[test]
    fn rare_characters_of_a_long_text_are_few() {
        let rare: Vec<String> = (0x81u8..=0xFE)
            .flat_map(|a| (0x40u8..=0xFE).map(move |b| [a, b]))
            .filter(|[a, b]| *b != 0x7F && (*a < 0xA1 || *b < 0xA1))
            .filter_map(|p| GBK.decode_without_bom_handling_and_without_replacement(&p).map(|s| s.into_owned()))
            .filter(|s| s.chars().all(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)))
            .collect();
        assert!(rare.len() > 10_000, "{}", rare.len());
        let mut d = Dice(60_606_060_606);
        for rows in [1000, 10_000, 60_000] {
            let mut text = String::from("id,name,note\n");
            for i in 0..rows {
                text.push_str(&format!("{i},"));
                for k in 0..11 {
                    match d.below(220) {
                        0 => text.push_str(&rare[d.below(rare.len())]),
                        _ => text.push(d.hanzi()),
                    }
                    if k == 2 {
                        text.push(',');
                    }
                }
                text.push('\n');
            }
            assert_eq!(whole(&GB18030.encode(&text).0, Pick::Auto), Ok(GB18030), "{rows} rows");
        }
    }

    /// `rows` lines of Chinese in GBK, each another one.
    fn gbk_rows(rows: usize) -> Vec<u8> {
        let mut d = Dice(31_415_926_535);
        let text: String = (0..rows).map(|i| format!("{i},{}\n", (0..8).map(|_| d.hanzi()).collect::<String>())).collect();
        GB18030.encode(&text).0.into_owned()
    }

    /// In a large GBK file a name happens to look like UTF-8 text now and then, or a line of real
    /// UTF-8 is in it: the user looks at just those places.
    #[test]
    fn a_few_places_like_utf8_in_a_large_gbk_file() {
        let rows = gbk_rows(200_000);
        assert_eq!(whole(&rows, Pick::Auto), Ok(GB18030));
        let name = GBK.encode("1,x'陳禕',").0.into_owned();
        let utf8 = "2,名称\n".as_bytes();
        let shown = |b: &[u8], pick| {
            let copy: Arc<[u8]> = b.into();
            let open = || -> DbResult<Box<dyn Read>> { Ok(Box::new(io::Cursor::new(copy.clone()))) };
            match decide(&open, pick, &mut |_| Ok(())).unwrap() {
                Err(Fault::Nearly { odd, .. }) => places(&open, &odd, &mut |_| Ok(())).unwrap(),
                r => panic!("{r:?}"),
            }
        };
        // Anywhere, also across the edge of a piece and at the very end.
        for at in [0, CHUNK - 3, CHUNK, rows.len()] {
            let at = rows[..at].iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
            let file = [&rows[..at], &name[..], &rows[at..]].concat();
            for pick in [Pick::Auto, Pick::Seen(GB18030)] {
                assert_eq!(shown(&file, pick), ["陳禕"], "{at}");
            }
            assert_eq!(of_bytes(&file), GB18030);
        }
        let file = [&rows[..], &name, utf8, utf8].concat();
        assert_eq!(shown(&file, Pick::Auto), ["陳禕", "鍚嶇О"]);
        // ("上海" in UTF-8 is two common characters of GBK: nothing to ask about.)
        assert_eq!(whole(&[&rows[..], "2,上海\n".as_bytes()].concat(), Pick::Auto), Ok(GB18030));
        // The preview of its start, too.
        let head = [&name[..], &rows].concat();
        assert_eq!(detect(&head[..65_536]).encoding, GB18030);
        // Not few compared with the rest, or too many: UTF-8 with something in it.
        // The same line of UTF-8 again and again is not rare: read as GB18030 only when nobody looks
        // and it is there 20 times at most (the user is asked in any case, and told how often).
        let rows = gbk_rows(60_000);
        for n in [1, 10, 20, 21, 100, 1000, 5000] {
            let file = [&rows[..], &utf8.repeat(n)].concat();
            match whole(&file, Pick::Auto) {
                Err(Fault::Nearly { times, rare, line, .. }) => assert_eq!((times, rare, line), (n as u64, n <= 20, 1), "{n}"),
                r => panic!("{n}: {r:?}"),
            }
        }
        let few = [&gbk_rows(900)[..], utf8].concat();
        assert!(matches!(whole(&few, Pick::Auto), Err(Fault::Mixed { .. })));
        let mut d = Dice(27_182_818_284);
        let many: String = (0..40).map(|i| format!("{i},{}{}\n", d.hanzi(), d.hanzi())).collect();
        assert!(matches!(whole(&[&rows[..], many.as_bytes()].concat(), Pick::Auto), Err(Fault::Mixed { .. })));
        // Binary data isn't Chinese, however much there is.
        assert!(matches!(whole(&[&rows[..], utf8, b"\xFF\xFF\n"].concat(), Pick::Auto), Err(Fault::Mixed { .. })));
    }

    #[test]
    fn utf8_text_next_to_binary_is_never_something_else() {
        let mut d = Dice(88_172_645_463_325_252);
        for (rows, names) in [(1, 50), (1000, 1), (8000, 50), (60_000, 200), (60_000, 1000)] {
            for name in ["客户名称", "张三", "女"] {
                let mut b = b"id,hash,name\n".to_vec();
                for i in 0..rows {
                    b.extend(format!("{i},").bytes());
                    b.extend((0..16).map(|_| d.below(256) as u8));
                    b.extend(b"\xFF,x\n");
                }
                for i in 0..names {
                    b.extend(format!("{i},,{name}\n").bytes());
                }
                for pick in [Pick::Auto, Pick::Seen(WINDOWS_1252), Pick::Seen(GB18030)] {
                    let r = whole(&b, pick);
                    assert!(matches!(r, Err(Fault::Mixed { .. } | Fault::Unknown { .. })), "{rows} {names} {name} {pick:?}: {r:?}");
                }
            }
        }
        // French has signs after a letter that make one character of UTF-8.
        let fr = WINDOWS_1252.encode("Réglé sur «\u{A0}Activé\u{A0}», puis «\u{A0}à\u{A0}» et café\u{A0}– fin\n").0.repeat(500);
        assert_eq!(whole(&fr, Pick::Seen(WINDOWS_1252)), Ok(WINDOWS_1252));
    }

    /// Other languages are never taken for Chinese without a question.
    #[test]
    fn other_languages_are_asked_about() {
        use encoding_rs::{EUC_JP, KOI8_R, WINDOWS_1251};
        let few = |enc: &'static Encoding, s: &str, else_as| assert_eq!(whole(&enc.encode(s).0, Pick::Auto), Err(Fault::Few { else_as }), "{s}");
        few(WINDOWS_1252, "INSERT INTO t VALUES ('Informações');", GB18030);
        few(EUC_KR, "id,상태\n1,완료\n2,대기\n", GB18030);
        few(EUC_JP, "東京,大阪", GB18030);
        few(GB18030, "男,女,北京", GB18030);
        // Valid UTF-8, and a character of GBK, EUC-JP or EUC-KR as well.
        few(GB18030, "'女'", UTF_8);
        few(EUC_JP, "1年", UTF_8);
        few(EUC_KR, "1회", UTF_8);
        // Real UTF-8 with little text: no question.
        for s in ["café", "Informações", "20 °C · £5", "Łódź, Ústí", "Привет", "1 年", "ünï", "₫5"] {
            assert_eq!(whole(s.as_bytes(), Pick::Auto), Ok(UTF_8), "{s}");
        }

        // Long files: each word of the language once, then kanji by the thousand.
        let mut d = Dice(88_172_645_463_325_252);
        let mut kana = String::new();
        let mut names = String::new();
        for _ in 0..20_000 {
            // (Characters of the first level of JIS X 0208.)
            let mut kanji = || EUC_JP.decode(&[0xB0 + d.below(31) as u8, 0xA1 + d.below(94) as u8]).0.into_owned();
            let word = format!("{}{}", kanji(), kanji());
            kana.push_str(&format!("{word}の設定を変更してください\n"));
            names.push_str(&format!("{word}\n"));
        }
        assert!(matches!(whole(&EUC_JP.encode(&kana).0, Pick::Auto), Err(Fault::Unknown { .. })));
        few(EUC_JP, &names, GB18030);
        let ru = "Настройки подключения к базе данных изменены, повторите попытку позже\n".repeat(50);
        for enc in [WINDOWS_1251, KOI8_R] {
            assert!(whole(&enc.encode(&ru).0, Pick::Auto).is_err(), "{}", enc.name());
        }
    }

    /// The words a question shows.
    #[test]
    fn words_to_look_at() {
        let of = |enc: &'static Encoding, s: &str| {
            let bytes: Arc<[u8]> = enc.encode(s).0.into();
            samples(&|| Ok(Box::new(io::Cursor::new(bytes.clone()))), GB18030, &mut |_| Ok(())).unwrap()
        };
        assert_eq!(of(GB18030, "id,name\n1,张三\n2,北京\n3,张三\n4,张三 (VIP)"), ["张三", "北京"]);
        assert_eq!(of(WINDOWS_1252, "INSERT INTO t VALUES ('Informações');"), ["Informa珲es"]);
        assert_eq!(of(GB18030, "一,二,三,四,五,六,七").len(), 5);
        let long = of(GB18030, &format!("{}好{}", "a".repeat(40), "的".repeat(40)));
        assert_eq!((long.len(), long[0].chars().count()), (1, 20));
        assert!(long[0].starts_with("aaaaaaaaaa好的"), "{long:?}");
    }

    /// Every reading of the file can be stopped.
    #[test]
    fn stop_works_in_each_pass() {
        let bytes: Arc<[u8]> = GB18030.encode(&ZH.repeat(40_000)).0.into();
        let open = || -> DbResult<Box<dyn Read>> { Ok(Box::new(io::Cursor::new(bytes.clone()))) };
        let mut steps = 0;
        assert_eq!(decide(&open, Pick::Auto, &mut |_| { steps += 1; Ok(()) }).unwrap(), Ok(GB18030));
        assert!(steps > 2 * bytes.len() / CHUNK, "{steps}");
        for n in 0..steps {
            let mut left = n;
            let r = decide(&open, Pick::Auto, &mut |_| {
                left = left.checked_sub(1).ok_or_else(|| DbError::query("stopped"))?;
                Ok(())
            });
            assert!(r.is_err(), "{n} of {steps}");
        }
    }

    /// Bytes that can't be read are an error after the text before them; never U+FFFD.
    #[test]
    fn a_bad_byte_is_an_error() {
        let mut s = Vec::new();
        let e = DecodeReader::new(&b"a\nb\xFFc"[..], UTF_8).read_to_end(&mut s).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(e.to_string().contains("2"), "{e}");
        assert_eq!(s, b"a\nb");
        assert!(DecodeReader::new(&"中".as_bytes()[..2], UTF_8).read_to_end(&mut s).is_err());
        let mut t = String::new();
        DecodeReader::lenient(&b"b\xFFc"[..], UTF_8).read_to_string(&mut t).unwrap();
        assert_eq!(t, "b\u{FFFD}c");
    }

    #[test]
    fn binary_junk_falls_back_to_latin1() {
        let d = detect(&[0x80, 0xFF, 0x80, 0xFF]);
        assert_eq!(d.encoding, WINDOWS_1252);
    }

    #[test]
    fn streaming_utf8_bom_is_dropped() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice("a,b\n".as_bytes());
        let mut s = String::new();
        DecodeReader::new(&bytes[..], UTF_8)
            .read_to_string(&mut s)
            .unwrap();
        assert_eq!(s, "a,b\n");
    }
}
