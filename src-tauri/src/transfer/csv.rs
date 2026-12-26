//! CSV / TSV: a writer with the usual options and a streaming reader that remembers which
//! fields were quoted, so an empty quoted field (`""`) and an empty unquoted one (NULL) stay
//! different, the way PostgreSQL's `COPY … CSV` treats them.

use std::io::{self, BufRead, Write};

use serde::{Deserialize, Serialize};

use super::value::{XColumn, XValue};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QuoteMode {
    /// Only fields that need it (delimiter, quote, line break, or text that would read as NULL).
    #[default]
    Minimal,
    /// Every non-NULL field.
    All,
    /// Every field that is not a number or boolean.
    NonNumeric,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CsvOptions {
    pub delimiter: char,
    pub quote: char,
    pub quote_mode: QuoteMode,
    pub header: bool,
    /// What NULL is written as (default: nothing).
    pub null_text: String,
    /// `"\n"` or `"\r\n"`.
    pub line_ending: String,
    /// "For Excel": a UTF-8 byte order mark, so Excel reads Chinese text correctly.
    pub bom: bool,
}

impl Default for CsvOptions {
    fn default() -> Self {
        Self {
            delimiter: ',',
            quote: '"',
            quote_mode: QuoteMode::Minimal,
            header: true,
            null_text: String::new(),
            line_ending: "\n".into(),
            bom: false,
        }
    }
}

impl CsvOptions {
    pub fn tsv() -> Self {
        Self {
            delimiter: '\t',
            ..Self::default()
        }
    }
}

pub struct CsvWriter<W: Write> {
    w: W,
    opts: CsvOptions,
    buf: String,
}

impl<W: Write> CsvWriter<W> {
    pub fn new(mut w: W, opts: CsvOptions) -> io::Result<Self> {
        if opts.bom {
            w.write_all(b"\xEF\xBB\xBF")?;
        }
        Ok(Self {
            w,
            opts,
            buf: String::with_capacity(256),
        })
    }

    pub fn write_header(&mut self, columns: &[XColumn]) -> io::Result<()> {
        if !self.opts.header {
            return Ok(());
        }
        self.buf.clear();
        for (i, c) in columns.iter().enumerate() {
            if i > 0 {
                self.buf.push(self.opts.delimiter);
            }
            let quote = self.opts.quote_mode != QuoteMode::Minimal || self.needs_quotes(&c.name);
            push_field(&mut self.buf, &c.name, quote, self.opts.quote);
        }
        self.buf.push_str(&self.opts.line_ending);
        self.w.write_all(self.buf.as_bytes())
    }

    pub fn write_row(&mut self, row: &[XValue]) -> io::Result<()> {
        self.buf.clear();
        for (i, v) in row.iter().enumerate() {
            if i > 0 {
                self.buf.push(self.opts.delimiter);
            }
            let Some(text) = v.text() else {
                self.buf.push_str(&self.opts.null_text);
                continue;
            };
            let numeric = matches!(
                v,
                XValue::Int(_)
                    | XValue::UInt(_)
                    | XValue::Float(_)
                    | XValue::Decimal(_)
                    | XValue::Bool(_)
            );
            let quote = match self.opts.quote_mode {
                QuoteMode::All => true,
                QuoteMode::NonNumeric => !numeric || self.needs_quotes(&text),
                QuoteMode::Minimal => self.needs_quotes(&text),
            };
            push_field(&mut self.buf, &text, quote, self.opts.quote);
        }
        self.buf.push_str(&self.opts.line_ending);
        self.w.write_all(self.buf.as_bytes())
    }

    fn needs_quotes(&self, s: &str) -> bool {
        // An empty string must not read back as NULL, nor text that equals the NULL marker.
        s.is_empty()
            || s == self.opts.null_text
            || s.contains([self.opts.delimiter, self.opts.quote, '\n', '\r'])
    }

    pub fn into_inner(self) -> W {
        self.w
    }

    pub fn get_mut(&mut self) -> &mut W {
        &mut self.w
    }
}

fn push_field(buf: &mut String, s: &str, quote: bool, q: char) {
    if !quote {
        buf.push_str(s);
        return;
    }
    buf.push(q);
    for c in s.chars() {
        if c == q {
            buf.push(q);
        }
        buf.push(c);
    }
    buf.push(q);
}

// ---------------------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------------------

/// One field as read: `quoted` tells `""` (empty text) from an empty field (NULL).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub text: String,
    pub quoted: bool,
}

impl Field {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            quoted: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum St {
    Start,
    Unquoted,
    Quoted,
    /// A quote inside a quoted field: the end of the field, or the first of two quotes.
    QuoteInQuoted,
}

/// Streaming CSV reader over UTF-8 text. Accepts LF, CRLF and CR line ends and line breaks
/// inside quoted fields; blank lines are skipped. A stray quote after a closing quote is
/// kept as text instead of failing the whole file.
pub struct CsvReader<R: BufRead> {
    r: R,
    delim: u8,
    quote: Option<u8>,
    /// Physical line (1-based) where the last record returned started.
    pub record_line: u64,
    line: u64,
    pending_cr: bool,
}

impl<R: BufRead> CsvReader<R> {
    /// `delim` and `quote` must be ASCII (`quote: None` = no quoting at all).
    pub fn new(r: R, delim: u8, quote: Option<u8>) -> Self {
        Self {
            r,
            delim,
            quote,
            record_line: 0,
            line: 1,
            pending_cr: false,
        }
    }

    pub fn next_record(&mut self) -> io::Result<Option<Vec<Field>>> {
        let mut fields: Vec<Field> = Vec::new();
        let mut cur: Vec<u8> = Vec::new();
        let mut quoted = false;
        let mut st = St::Start;
        let mut started = false;
        loop {
            let buf = self.r.fill_buf()?;
            if buf.is_empty() {
                // End of input.
                if !started {
                    return Ok(None);
                }
                fields.push(field(cur, quoted)?);
                return Ok(Some(fields));
            }
            let mut used = 0;
            let mut done = false;
            for &b in buf {
                used += 1;
                if self.pending_cr {
                    self.pending_cr = false;
                    if b == b'\n' {
                        continue; // the LF of a CRLF already counted
                    }
                }
                if !started {
                    if b == b'\n' || b == b'\r' {
                        // Blank line.
                        self.line += 1;
                        self.pending_cr = b == b'\r';
                        continue;
                    }
                    started = true;
                    self.record_line = self.line;
                }
                match st {
                    St::Start | St::Unquoted => {
                        if st == St::Start && Some(b) == self.quote {
                            st = St::Quoted;
                            quoted = true;
                        } else if b == self.delim {
                            fields.push(field(std::mem::take(&mut cur), quoted)?);
                            quoted = false;
                            st = St::Start;
                        } else if b == b'\n' || b == b'\r' {
                            self.line += 1;
                            self.pending_cr = b == b'\r';
                            done = true;
                            break;
                        } else {
                            cur.push(b);
                            st = St::Unquoted;
                        }
                    }
                    St::Quoted => {
                        if Some(b) == self.quote {
                            st = St::QuoteInQuoted;
                        } else {
                            if b == b'\n' {
                                self.line += 1;
                            }
                            cur.push(b);
                        }
                    }
                    St::QuoteInQuoted => {
                        if Some(b) == self.quote {
                            cur.push(b);
                            st = St::Quoted;
                        } else if b == self.delim {
                            fields.push(field(std::mem::take(&mut cur), quoted)?);
                            quoted = false;
                            st = St::Start;
                        } else if b == b'\n' || b == b'\r' {
                            self.line += 1;
                            self.pending_cr = b == b'\r';
                            done = true;
                            break;
                        } else {
                            // `"abc"def`: keep going as text.
                            cur.push(b);
                            st = St::Unquoted;
                        }
                    }
                }
            }
            self.r.consume(used);
            if done {
                fields.push(field(cur, quoted)?);
                return Ok(Some(fields));
            }
        }
    }
}

fn field(bytes: Vec<u8>, quoted: bool) -> io::Result<Field> {
    let text = String::from_utf8(bytes)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    Ok(Field { text, quoted })
}

/// Reads every record of `text` (sniffing, previews).
pub fn parse_all(text: &str, delim: u8, quote: Option<u8>, max: usize) -> Vec<Vec<Field>> {
    let mut r = CsvReader::new(text.as_bytes(), delim, quote);
    let mut out = Vec::new();
    while out.len() < max {
        match r.next_record() {
            Ok(Some(rec)) => out.push(rec),
            _ => break,
        }
    }
    out
}

/// Guesses the delimiter from the first lines: the candidate that splits the most lines
/// into the same number (> 1) of fields. `.tsv` files prefer tabs.
pub fn sniff_delimiter(sample: &str, prefer_tab: bool) -> u8 {
    // Only whole lines: the sample may stop in the middle of one.
    let cut = sample.rfind('\n').map(|i| &sample[..=i]).unwrap_or(sample);
    let candidates: &[u8] = if prefer_tab { b"\t,;|" } else { b",\t;|" };
    let mut best = (candidates[0], 0usize, 0usize);
    for &d in candidates {
        let recs = parse_all(cut, d, Some(b'"'), 50);
        let mut counts: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
        for r in &recs {
            *counts.entry(r.len()).or_default() += 1;
        }
        let (width, agree) = counts
            .into_iter()
            .filter(|(w, _)| *w > 1)
            .max_by_key(|(w, n)| (*n, *w))
            .unwrap_or((1, 0));
        if agree > best.2 || (agree == best.2 && agree > 0 && width > best.1 && best.1 <= 1) {
            best = (d, width, agree);
        }
    }
    best.0
}

/// Whether the first record looks like column names: all non-empty, distinct, and none a
/// number or a date — or a column is numeric below but text in the first row.
pub fn sniff_header(records: &[Vec<Field>]) -> bool {
    let Some(first) = records.first() else {
        return true;
    };
    let looks_like_value = |s: &str| {
        let t = s.trim();
        super::value::is_number(t) || super::infer::looks_like_date(t)
    };
    let names_ok = first
        .iter()
        .all(|f| !f.text.trim().is_empty() && !looks_like_value(&f.text));
    let mut seen = std::collections::HashSet::new();
    let distinct = first
        .iter()
        .all(|f| seen.insert(f.text.trim().to_lowercase()));
    if names_ok && distinct {
        return true;
    }
    if records.len() < 2 {
        return false;
    }
    // A column whose first value is text while every later value is a number.
    (0..first.len()).any(|i| {
        let head = &first[i].text;
        !head.trim().is_empty()
            && !looks_like_value(head)
            && records[1..]
                .iter()
                .filter_map(|r| r.get(i))
                .filter(|f| !f.text.is_empty())
                .all(|f| super::value::is_number(f.text.trim()))
            && records[1..]
                .iter()
                .any(|r| r.get(i).is_some_and(|f| !f.text.is_empty()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::value::XType;

    fn cols(names: &[&str]) -> Vec<XColumn> {
        names
            .iter()
            .map(|n| XColumn {
                name: n.to_string(),
                type_name: String::new(),
                xtype: XType::Text,
            })
            .collect()
    }

    fn write(opts: CsvOptions, rows: &[Vec<XValue>]) -> String {
        let mut w = CsvWriter::new(Vec::new(), opts).unwrap();
        w.write_header(&cols(&["id", "name", "note"])).unwrap();
        for r in rows {
            w.write_row(r).unwrap();
        }
        String::from_utf8(w.into_inner()).unwrap()
    }

    #[test]
    fn quotes_line_breaks_delimiters_and_null() {
        let rows = vec![
            vec![XValue::Int(1), XValue::Text("a,b".into()), XValue::Null],
            vec![
                XValue::Int(2),
                XValue::Text("say \"hi\"".into()),
                XValue::Text(String::new()),
            ],
            vec![
                XValue::Int(3),
                XValue::Text("line1\nline2".into()),
                XValue::Text("中文 😀".into()),
            ],
        ];
        let out = write(CsvOptions::default(), &rows);
        assert_eq!(
            out,
            "id,name,note\n1,\"a,b\",\n2,\"say \"\"hi\"\"\",\"\"\n3,\"line1\nline2\",中文 😀\n"
        );
        // Reads back the same, NULL and "" still apart.
        let recs = parse_all(&out, b',', Some(b'"'), 100);
        assert_eq!(recs.len(), 4);
        assert_eq!(recs[1][1].text, "a,b");
        assert_eq!(
            recs[1][2],
            Field {
                text: String::new(),
                quoted: false
            }
        );
        assert_eq!(recs[2][1].text, "say \"hi\"");
        assert_eq!(
            recs[2][2],
            Field {
                text: String::new(),
                quoted: true
            }
        );
        assert_eq!(recs[3][1].text, "line1\nline2");
        assert_eq!(recs[3][2].text, "中文 😀");
    }

    #[test]
    fn tsv_crlf_null_marker_and_quote_all() {
        let opts = CsvOptions {
            delimiter: '\t',
            line_ending: "\r\n".into(),
            null_text: "NULL".into(),
            quote_mode: QuoteMode::All,
            ..CsvOptions::default()
        };
        let rows = vec![vec![
            XValue::Int(1),
            XValue::Text("NULL".into()),
            XValue::Null,
        ]];
        let out = write(opts, &rows);
        assert_eq!(
            out,
            "\"id\"\t\"name\"\t\"note\"\r\n\"1\"\t\"NULL\"\tNULL\r\n"
        );
        let recs = parse_all(&out, b'\t', Some(b'"'), 10);
        assert_eq!(recs.len(), 2);
        assert_eq!(
            recs[1][1],
            Field {
                text: "NULL".into(),
                quoted: true
            }
        );
        assert_eq!(
            recs[1][2],
            Field {
                text: "NULL".into(),
                quoted: false
            }
        );
    }

    #[test]
    fn minimal_quotes_a_value_equal_to_the_null_marker() {
        let opts = CsvOptions {
            null_text: "\\N".into(),
            ..CsvOptions::default()
        };
        let out = write(
            opts,
            &[vec![
                XValue::Int(1),
                XValue::Text("\\N".into()),
                XValue::Null,
            ]],
        );
        assert_eq!(out.lines().nth(1).unwrap(), "1,\"\\N\",\\N");
    }

    #[test]
    fn bom_and_semicolons_and_single_quotes() {
        let opts = CsvOptions {
            delimiter: ';',
            quote: '\'',
            bom: true,
            ..CsvOptions::default()
        };
        let out = write(
            opts,
            &[vec![
                XValue::Int(1),
                XValue::Text("it's;x".into()),
                XValue::Float(0.5),
            ]],
        );
        assert!(out.starts_with('\u{feff}'));
        assert_eq!(
            out.trim_start_matches('\u{feff}'),
            "id;name;note\n1;'it''s;x';0.5\n"
        );
    }

    #[test]
    fn non_numeric_quote_mode() {
        let opts = CsvOptions {
            quote_mode: QuoteMode::NonNumeric,
            ..CsvOptions::default()
        };
        let out = write(
            opts,
            &[vec![
                XValue::Decimal("12.50".into()),
                XValue::Text("x".into()),
                XValue::Bool(true),
            ]],
        );
        assert_eq!(out.lines().nth(1).unwrap(), "12.50,\"x\",true");
    }

    #[test]
    fn reader_handles_cr_and_blank_lines_and_stray_quotes() {
        let recs = parse_all("a,b\r\n\r\n1,\"x\"y\r2,3", b',', Some(b'"'), 10);
        assert_eq!(recs.len(), 3);
        assert_eq!(recs[1][1].text, "xy");
        assert_eq!(recs[2][0].text, "2");
        let mut r = CsvReader::new("h\n\"multi\nline\"\nnext\n".as_bytes(), b',', Some(b'"'));
        r.next_record().unwrap();
        assert_eq!(r.record_line, 1);
        r.next_record().unwrap();
        assert_eq!(r.record_line, 2);
        r.next_record().unwrap();
        assert_eq!(r.record_line, 4);
    }

    #[test]
    fn sniffing() {
        assert_eq!(sniff_delimiter("a,b,c\n1,2,3\n4,5,6\n", false), b',');
        assert_eq!(sniff_delimiter("a\tb\tc\n1\t2,5\t3\n", false), b'\t');
        assert_eq!(
            sniff_delimiter("名字;价格\n苹果;1,5\n梨;2,0\n", false),
            b';'
        );
        assert_eq!(sniff_delimiter("a|b\n1|2\n", false), b'|');
        let recs = parse_all("编号,姓名\n1,张三\n", b',', Some(b'"'), 10);
        assert!(sniff_header(&recs));
        let recs = parse_all("1,张三\n2,李四\n", b',', Some(b'"'), 10);
        assert!(!sniff_header(&recs));
        let recs = parse_all("2024-01-01,9\n2024-01-02,8\n", b',', Some(b'"'), 10);
        assert!(!sniff_header(&recs));
    }
}
