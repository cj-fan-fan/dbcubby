//! Statement splitting for `.sql` files, streamed: a port of `src/lib/sql.ts` (`scanSql`)
//! that reads the file in pieces and yields one statement at a time, so a multi-gigabyte
//! dump never sits in memory and never goes through the editor.
//!
//! It knows what the database's own command-line client knows (see sql.ts):
//! - all: quotes, quoted identifiers, `--` and `/* */` comments;
//! - MySQL: `#` comments, backslash escapes, `/*! … */` executable comments (kept as code) and
//!   client-side `DELIMITER $$` lines;
//! - PostgreSQL: `$$` / `$tag$` bodies, nested block comments, `E'…'` escapes and
//!   `CREATE FUNCTION|PROCEDURE … BEGIN ATOMIC … END` bodies;
//! - SQLite: `[identifiers]` and `CREATE TRIGGER … BEGIN … END;` bodies.
//!
//! Streaming: the scanner only ever sees whole lines (a `DELIMITER` line is complete), and the
//! unfinished statement at the end of what was read is scanned again from its start once more
//! text has arrived. Each refill reads at least as much as is pending, so a huge statement
//! (a long extended INSERT) costs linear, not quadratic, time.

use std::collections::VecDeque;
use std::io::{self, Read};

use crate::drivers::DbKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Mysql,
    Postgres,
    Sqlite,
    Generic,
}

impl From<DbKind> for Dialect {
    fn from(k: DbKind) -> Self {
        match k {
            DbKind::Mysql => Dialect::Mysql,
            DbKind::Postgres => Dialect::Postgres,
            DbKind::Sqlite => Dialect::Sqlite,
            _ => Dialect::Generic,
        }
    }
}

/// Result of scanning a piece of text (byte offsets into it).
#[derive(Debug, Default)]
pub struct Scan {
    /// `(from, to)` of each complete statement's text, without the terminator, trimmed.
    pub statements: Vec<(usize, usize)>,
    /// Terminator in effect at the end (MySQL `DELIMITER`).
    pub delimiter: String,
    /// Where the unfinished statement starts (the length of the text if there is none). With
    /// `eof` the last statement counts as finished and `pending` is the text's length.
    pub pending: usize,
}

const SPACE: &[u8] = b" \t\n\r\x0c\x0b";

fn is_space(c: u8) -> bool {
    SPACE.contains(&c)
}

fn is_word_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

fn is_word_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}

/// SQLite `sqlite3_complete` states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lite {
    Start,
    Normal,
    Explain,
    Create,
    Trigger,
    Semi,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiteToken {
    Semi,
    Other,
    Explain,
    Create,
    Temp,
    Trigger,
    End,
}

fn lite_next(state: Lite, t: LiteToken) -> Lite {
    use Lite as L;
    use LiteToken as T;
    let next = match (state, t) {
        (L::Start, T::Semi) => Some(L::Start),
        (L::Start, T::Explain) => Some(L::Explain),
        (L::Start, T::Create) => Some(L::Create),
        (L::Normal, T::Semi) => Some(L::Start),
        (L::Explain, T::Semi) => Some(L::Start),
        (L::Explain, T::Other) => Some(L::Explain),
        (L::Explain, T::Create) => Some(L::Create),
        (L::Create, T::Semi) => Some(L::Start),
        (L::Create, T::Temp) => Some(L::Create),
        (L::Create, T::Trigger) => Some(L::Trigger),
        (L::Trigger, T::Semi) => Some(L::Semi),
        (L::Semi, T::Semi) => Some(L::Semi),
        (L::Semi, T::End) => Some(L::End),
        (L::End, T::Semi) => Some(L::Start),
        _ => None,
    };
    next.unwrap_or(if matches!(state, L::Trigger | L::Semi | L::End) {
        L::Trigger
    } else {
        L::Normal
    })
}

struct Scanner<'a> {
    src: &'a [u8],
    /// Whether `src[0]` starts a line (false when it follows a terminator mid-line).
    line_start: bool,
    out: Vec<(usize, usize)>,
    start: usize,
    from: Option<usize>,
    lead_comment: Option<usize>,
    last_content: Option<usize>,
    words: usize,
    first_words: Vec<String>,
    depth: usize,
    lite: Lite,
}

impl Scanner<'_> {
    fn reset(&mut self, at: usize) {
        self.start = at;
        self.from = None;
        self.lead_comment = None;
        self.last_content = None;
        self.words = 0;
        self.first_words.clear();
        self.depth = 0;
        self.lite = Lite::Start;
    }

    fn content(&mut self, at: usize, end: usize) {
        if self.from.is_none() {
            self.from = Some(self.lead_comment.unwrap_or(at));
        }
        self.last_content = Some(end);
    }

    fn comment(&mut self, at: usize) {
        if self.from.is_some() || self.lead_comment.is_some() {
            return;
        }
        // Only a comment that starts its own line belongs to the next statement.
        let line_start = match self.src[..at].iter().rposition(|&c| c == b'\n') {
            Some(p) => p + 1,
            None if self.line_start => 0,
            None => return,
        };
        if line_start >= self.start && self.src[line_start..at].iter().all(|&c| is_space(c)) {
            self.lead_comment = Some(at);
        }
    }

    fn finish(&mut self, end_text: usize, end_all: usize) {
        if let (Some(from), Some(last)) = (self.from, self.last_content) {
            if last > from {
                let mut to = end_text;
                while to > from && is_space(self.src[to - 1]) {
                    to -= 1;
                }
                self.out.push((from, to));
            }
        }
        self.reset(end_all);
    }

    fn pg_routine(&self) -> bool {
        let w = |i: usize| self.first_words.get(i).map(String::as_str);
        w(0) == Some("CREATE")
            && (matches!(w(1), Some("FUNCTION" | "PROCEDURE"))
                || (w(1) == Some("OR")
                    && w(2) == Some("REPLACE")
                    && matches!(w(3), Some("FUNCTION" | "PROCEDURE"))))
    }

    fn lite_token(&mut self, t: LiteToken) {
        self.lite = lite_next(self.lite, t);
    }
}

fn find(src: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from > src.len() {
        return None;
    }
    src[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// `DELIMITER xx` at `i` (the start of a line): `(end of the line, new delimiter)`.
fn delimiter_line(src: &[u8], i: usize) -> Option<(usize, Option<String>)> {
    let line_end = src[i..]
        .iter()
        .position(|&c| c == b'\n')
        .map_or(src.len(), |p| p + i);
    let line = &src[i..line_end];
    let mut j = 0;
    while j < line.len() && (line[j] == b' ' || line[j] == b'\t') {
        j += 1;
    }
    let kw = b"delimiter";
    if line.len() < j + kw.len() || !line[j..j + kw.len()].eq_ignore_ascii_case(kw) {
        return None;
    }
    let rest = &line[j + kw.len()..];
    // `DELIMITER` alone, or followed by blanks and the new terminator.
    if !rest.is_empty() && rest[0] != b' ' && rest[0] != b'\t' && rest[0] != b'\r' {
        return None;
    }
    let rest = String::from_utf8_lossy(rest);
    let token = rest
        .split([' ', '\t', '\r'])
        .find(|t| !t.is_empty())
        .unwrap_or("");
    let token = unquote_delimiter(token);
    Some((
        line_end,
        if token.is_empty() {
            None
        } else {
            Some(token.to_string())
        },
    ))
}

/// `DELIMITER '$$'` and `DELIMITER $$` mean the same.
fn unquote_delimiter(t: &str) -> &str {
    let b = t.as_bytes();
    if b.len() >= 3 && matches!(b[0], b'\'' | b'"' | b'`') && b[b.len() - 1] == b[0] {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

fn skip_block_comment(src: &[u8], i: usize, nested: bool) -> usize {
    let mut j = i + 2;
    let mut level = 1;
    while j < src.len() {
        if src[j] == b'*' && src.get(j + 1) == Some(&b'/') {
            level -= 1;
            j += 2;
            if level == 0 {
                return j;
            }
            continue;
        }
        if nested && src[j] == b'/' && src.get(j + 1) == Some(&b'*') {
            level += 1;
            j += 2;
            continue;
        }
        j += 1;
    }
    src.len()
}

fn skip_quoted(src: &[u8], i: usize, q: u8, backslash: bool) -> usize {
    let mut j = i + 1;
    while j < src.len() {
        let c = src[j];
        if backslash && c == b'\\' {
            j += 2;
            continue;
        }
        if c == q {
            if src.get(j + 1) == Some(&q) {
                j += 2;
                continue;
            }
            return j + 1;
        }
        j += 1;
    }
    src.len()
}

/// Dollar-quote tag at `i` (`$$` or `$tag$`).
fn dollar_tag(src: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    if j < src.len() && is_word_start(src[j]) {
        j += 1;
        while j < src.len()
            && j - i < 128
            && (src[j].is_ascii_alphanumeric() || src[j] == b'_' || src[j] >= 0x80)
        {
            j += 1;
        }
    }
    (src.get(j) == Some(&b'$')).then_some(j + 1)
}

/// Splits `src` into statements. With `eof` false, the statement left unfinished at the end
/// is not returned and `pending` says where it starts. `line_start`: whether `src` begins at
/// the start of a line (it does unless it continues after a terminator).
pub fn scan(src: &[u8], dialect: Dialect, delimiter: &str, eof: bool, line_start: bool) -> Scan {
    let mysql = dialect == Dialect::Mysql;
    let pg = dialect == Dialect::Postgres;
    let lite = dialect == Dialect::Sqlite;
    let n = src.len();
    let mut delim: Vec<u8> = if mysql && !delimiter.is_empty() {
        delimiter.as_bytes().to_vec()
    } else {
        b";".to_vec()
    };
    let mut s = Scanner {
        src,
        line_start,
        out: Vec::new(),
        start: 0,
        from: None,
        lead_comment: None,
        last_content: None,
        words: 0,
        first_words: Vec::new(),
        depth: 0,
        lite: Lite::Start,
    };

    let mut i = 0;
    while i < n {
        let c = src[i];
        let next = src.get(i + 1).copied();

        if mysql
            && s.from.is_none()
            && (if i == 0 {
                line_start
            } else {
                src[i - 1] == b'\n'
            })
        {
            if let Some((line_end, token)) = delimiter_line(src, i) {
                if let Some(t) = token {
                    delim = t.into_bytes();
                }
                s.reset((line_end + 1).min(n));
                i = line_end + 1;
                continue;
            }
        }

        if mysql {
            if src[i..].starts_with(&delim) {
                s.finish(i, i + delim.len());
                i += delim.len();
                continue;
            }
        } else if c == b';' {
            if pg && s.depth > 0 {
                s.content(i, i + 1);
                i += 1;
                continue;
            }
            if lite && s.from.is_some() {
                s.lite_token(LiteToken::Semi);
                if s.lite != Lite::Start {
                    s.last_content = Some(i + 1);
                    i += 1;
                    continue;
                }
            }
            s.finish(i, i + 1);
            i += 1;
            continue;
        }

        if is_space(c) {
            i += 1;
            continue;
        }

        let dash = c == b'-'
            && next == Some(b'-')
            && (!mysql || i + 2 >= n || is_space(src[i + 2]) || src[i + 2] < 32);
        if dash || (mysql && c == b'#') {
            s.comment(i);
            // PostgreSQL also ends it at a lone carriage return (its scanner's `--[^\n\r]*`).
            i = src[i..]
                .iter()
                .position(|&c| c == b'\n' || (pg && c == b'\r'))
                .map_or(n, |p| p + i);
            continue;
        }
        if c == b'/' && next == Some(b'*') {
            if mysql && matches!(src.get(i + 2), Some(b'!' | b'+')) {
                let end = find(src, b"*/", i + 3).map_or(n, |p| p + 2);
                s.content(i, end);
                i = end;
                continue;
            }
            s.comment(i);
            i = skip_block_comment(src, i, pg);
            continue;
        }

        if c == b'\'' || c == b'"' || c == b'`' || (lite && c == b'[') {
            let end = if c == b'[' {
                src[i + 1..]
                    .iter()
                    .position(|&c| c == b']')
                    .map_or(n, |p| p + i + 2)
            } else {
                let backslash = (mysql && c != b'`')
                    || (pg
                        && c == b'\''
                        && i >= 1
                        && (src[i - 1] == b'E' || src[i - 1] == b'e')
                        && !(i >= 2 && is_word_char(src[i - 2])));
                skip_quoted(src, i, c, backslash)
            };
            s.content(i, end);
            if lite {
                s.lite_token(LiteToken::Other);
            }
            i = end;
            continue;
        }

        if pg && c == b'$' && !(i > 0 && is_word_char(src[i - 1])) {
            if let Some(tag_end) = dollar_tag(src, i) {
                let tag = &src[i..tag_end];
                let end = find(src, tag, tag_end).map_or(n, |p| p + tag.len());
                s.content(i, end);
                i = end;
                continue;
            }
        }

        if !mysql && is_word_start(c) {
            let mut j = i + 1;
            while j < n && is_word_char(src[j]) {
                j += 1;
            }
            s.content(i, j);
            if pg || lite {
                let word = String::from_utf8_lossy(&src[i..j]).to_ascii_uppercase();
                if pg {
                    if s.words < 4 {
                        s.first_words.push(word.clone());
                    }
                    s.words += 1;
                    if s.pg_routine() {
                        if word == "BEGIN" || (word == "CASE" && s.depth >= 1) {
                            s.depth += 1;
                        } else if word == "END" && s.depth > 0 {
                            s.depth -= 1;
                        }
                    }
                } else {
                    s.lite_token(match word.as_str() {
                        "EXPLAIN" => LiteToken::Explain,
                        "CREATE" => LiteToken::Create,
                        "TEMP" | "TEMPORARY" => LiteToken::Temp,
                        "TRIGGER" => LiteToken::Trigger,
                        "END" => LiteToken::End,
                        _ => LiteToken::Other,
                    });
                }
            }
            i = j;
            continue;
        }

        s.content(i, i + 1);
        if lite {
            s.lite_token(LiteToken::Other);
        }
        i += 1;
    }
    let pending = if eof {
        s.finish(n, n);
        n
    } else {
        s.start
    };
    Scan {
        statements: s.out,
        delimiter: String::from_utf8_lossy(&delim).into_owned(),
        pending,
    }
}

/// Splits a whole text (tests, small inputs).
pub fn split(src: &str, dialect: Dialect) -> Vec<String> {
    let r = scan(src.as_bytes(), dialect, ";", true, true);
    r.statements
        .iter()
        .map(|&(a, b)| src[a..b].to_string())
        .collect()
}

/// One statement read from a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    pub text: String,
    /// 1-based line of the statement's first character.
    pub line: u64,
}

const CHUNK: usize = 256 * 1024;

/// Reads statements one by one from UTF-8 text (wrap the file in a `DecodeReader`).
pub struct StatementReader<R> {
    reader: R,
    dialect: Dialect,
    delimiter: String,
    buf: Vec<u8>,
    eof: bool,
    ready: VecDeque<Statement>,
    /// Line number at `buf[0]`, and whether `buf[0]` starts a line.
    line: u64,
    line_start: bool,
    chunk: usize,
}

impl<R: Read> StatementReader<R> {
    pub fn new(reader: R, dialect: Dialect) -> Self {
        Self {
            reader,
            dialect,
            delimiter: ";".into(),
            buf: Vec::new(),
            eof: false,
            ready: VecDeque::new(),
            line: 1,
            line_start: true,
            chunk: CHUNK,
        }
    }

    #[cfg(test)]
    fn with_chunk(mut self, chunk: usize) -> Self {
        self.chunk = chunk;
        self
    }

    /// Reads at least `want` more bytes (or up to the end of the input).
    fn fill(&mut self, want: usize) -> io::Result<()> {
        let target = self.buf.len() + want;
        let mut chunk = vec![0u8; 64 * 1024];
        while self.buf.len() < target {
            let n = match self.reader.read(&mut chunk) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if n == 0 {
                self.eof = true;
                break;
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
        Ok(())
    }

    pub fn next_statement(&mut self) -> io::Result<Option<Statement>> {
        loop {
            if let Some(s) = self.ready.pop_front() {
                return Ok(Some(s));
            }
            if self.eof && self.buf.is_empty() {
                return Ok(None);
            }
            if !self.eof {
                // At least as much as is pending: rescanning stays linear overall.
                self.fill(self.chunk.max(self.buf.len()))?;
            }
            // Whole lines only, so a DELIMITER line is never cut.
            let cut = if self.eof {
                self.buf.len()
            } else {
                match self.buf.iter().rposition(|&c| c == b'\n') {
                    Some(p) => p + 1,
                    None => continue,
                }
            };
            let r = scan(
                &self.buf[..cut],
                self.dialect,
                &self.delimiter,
                self.eof,
                self.line_start,
            );
            let mut line = self.line;
            let mut counted = 0;
            for (from, to) in r.statements {
                line += count_lines(&self.buf[counted..from]);
                counted = from;
                self.ready.push_back(Statement {
                    text: String::from_utf8_lossy(&self.buf[from..to]).into_owned(),
                    line,
                });
            }
            self.delimiter = r.delimiter;
            let consumed = r.pending.min(cut);
            self.line = line + count_lines(&self.buf[counted..consumed]);
            if consumed > 0 {
                self.line_start = self.buf[consumed - 1] == b'\n';
            }
            self.buf.drain(..consumed);
            if self.eof {
                self.buf.clear();
            }
        }
    }
}

fn count_lines(b: &[u8]) -> u64 {
    b.iter().filter(|&&c| c == b'\n').count() as u64
}

impl<R: Read> Iterator for StatementReader<R> {
    type Item = io::Result<Statement>;
    fn next(&mut self) -> Option<Self::Item> {
        self.next_statement().transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(src: &str, d: Dialect) -> Vec<String> {
        split(src, d)
    }

    fn texts_from(src: &str, d: Dialect, delimiter: &str) -> Vec<String> {
        let r = scan(src.as_bytes(), d, delimiter, true, true);
        r.statements
            .iter()
            .map(|&(a, b)| src[a..b].to_string())
            .collect()
    }

    const ALL: [Dialect; 4] = [
        Dialect::Mysql,
        Dialect::Postgres,
        Dialect::Sqlite,
        Dialect::Generic,
    ];

    #[test]
    fn semicolons_strings_comments() {
        for d in ALL {
            assert_eq!(
                texts("SELECT 1;\n  SELECT 2 ;SELECT 3", d),
                ["SELECT 1", "SELECT 2", "SELECT 3"]
            );
            assert_eq!(
                texts("SELECT ';' AS a; SELECT 2", d),
                ["SELECT ';' AS a", "SELECT 2"]
            );
            assert_eq!(
                texts("SELECT 'it''s; fine'; SELECT 2", d),
                ["SELECT 'it''s; fine'", "SELECT 2"]
            );
            assert_eq!(
                texts("SELECT 1 /* ; */ + 1; SELECT 2", d),
                ["SELECT 1 /* ; */ + 1", "SELECT 2"]
            );
            assert_eq!(
                texts("SELECT 1 -- a;b\n+ 1; SELECT 2", d),
                ["SELECT 1 -- a;b\n+ 1", "SELECT 2"]
            );
        }
        assert_eq!(
            texts("SELECT 1 AS \"a;b\"; SELECT 2", Dialect::Postgres),
            ["SELECT 1 AS \"a;b\"", "SELECT 2"]
        );
        assert_eq!(
            texts("SELECT `a``;b` FROM t; SELECT 2", Dialect::Mysql),
            ["SELECT `a``;b` FROM t", "SELECT 2"]
        );
        assert_eq!(
            texts("SELECT [a;b] FROM t; SELECT 2", Dialect::Sqlite),
            ["SELECT [a;b] FROM t", "SELECT 2"]
        );
        assert!(texts(";;  ;\n-- nothing\n/* here */ ;", Dialect::Postgres).is_empty());
        assert_eq!(
            texts("-- users\nSELECT 1;", Dialect::Postgres),
            ["-- users\nSELECT 1"]
        );
        assert_eq!(
            texts("SELECT 1; -- one\nSELECT 2;", Dialect::Postgres),
            ["SELECT 1", "SELECT 2"]
        );
        assert_eq!(
            texts("SELECT 'abc; SELECT 2", Dialect::Postgres),
            ["SELECT 'abc; SELECT 2"]
        );
    }

    #[test]
    fn mysql() {
        let m = Dialect::Mysql;
        assert_eq!(
            texts("SELECT 1 # a;b\n; SELECT 2", m),
            ["SELECT 1 # a;b", "SELECT 2"]
        );
        assert_eq!(
            texts("SELECT 1--1; SELECT 2", m),
            ["SELECT 1--1", "SELECT 2"]
        );
        assert_eq!(
            texts("SELECT 'it\\'s; ok'; SELECT 2", m),
            ["SELECT 'it\\'s; ok'", "SELECT 2"]
        );
        assert_eq!(
            texts(
                "/*!40101 SET NAMES utf8mb4 */;\n/*!40014 SET FOREIGN_KEY_CHECKS=0 */;",
                m
            ),
            [
                "/*!40101 SET NAMES utf8mb4 */",
                "/*!40014 SET FOREIGN_KEY_CHECKS=0 */"
            ]
        );
        let proc = "DELIMITER $$\nCREATE PROCEDURE p(IN n INT)\nBEGIN\n  DECLARE s VARCHAR(10) DEFAULT 'a;b';\n  IF n > 0 THEN SELECT s; END IF;\nEND$$\nDELIMITER ;\n\nCALL p(1);\nSELECT 2;";
        let r = scan(proc.as_bytes(), m, ";", true, true);
        let st: Vec<&str> = r.statements.iter().map(|&(a, b)| &proc[a..b]).collect();
        assert_eq!(
            st,
            [
                "CREATE PROCEDURE p(IN n INT)\nBEGIN\n  DECLARE s VARCHAR(10) DEFAULT 'a;b';\n  IF n > 0 THEN SELECT s; END IF;\nEND",
                "CALL p(1)",
                "SELECT 2"
            ]
        );
        assert_eq!(r.delimiter, ";");
        assert_eq!(
            texts("delimiter //\nCREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW BEGIN SET NEW.x = 1; END //\ndelimiter ;\nSELECT 1;", m),
            ["CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW BEGIN SET NEW.x = 1; END", "SELECT 1"]
        );
        assert_eq!(
            texts("DELIMITER '$$'\nSELECT 1$$\nSELECT 2$$", m),
            ["SELECT 1", "SELECT 2"]
        );
        assert_eq!(
            texts("DELIMITER ;;\nSELECT 1;;SELECT 2;;", m),
            ["SELECT 1", "SELECT 2"]
        );
        assert_eq!(
            texts("SELECT 'x\nDELIMITER $$'; SELECT 2", m),
            ["SELECT 'x\nDELIMITER $$'", "SELECT 2"]
        );
        assert_eq!(
            texts("SELECT delimiter FROM t; SELECT 2", m),
            ["SELECT delimiter FROM t", "SELECT 2"]
        );
        assert_eq!(
            texts_from("SELECT 1; SELECT 2$$ SELECT 3$$", m, "$$"),
            ["SELECT 1; SELECT 2", "SELECT 3"]
        );
        // Windows line endings.
        assert_eq!(
            texts("DELIMITER $$\r\nSELECT 1$$\r\nDELIMITER ;\r\nSELECT 2;", m),
            ["SELECT 1", "SELECT 2"]
        );
    }

    #[test]
    fn postgres() {
        let p = Dialect::Postgres;
        let f = "CREATE OR REPLACE FUNCTION f() RETURNS int AS $$\nBEGIN\n  RAISE NOTICE 'x;y';\n  RETURN 1;\nEND;\n$$ LANGUAGE plpgsql;\nSELECT f();";
        let st = texts(f, p);
        assert_eq!(st.len(), 2);
        assert!(st[0].ends_with("$$ LANGUAGE plpgsql"));
        assert_eq!(
            texts("DO $fn$ BEGIN PERFORM '$$;'; END $fn$; SELECT 2", p),
            ["DO $fn$ BEGIN PERFORM '$$;'; END $fn$", "SELECT 2"]
        );
        assert_eq!(
            texts("PREPARE q AS SELECT $1; EXECUTE q(1)", p),
            ["PREPARE q AS SELECT $1", "EXECUTE q(1)"]
        );
        assert_eq!(
            texts("SELECT a$b$ FROM t; SELECT 2", p),
            ["SELECT a$b$ FROM t", "SELECT 2"]
        );
        let atomic = "CREATE FUNCTION g(a int) RETURNS int LANGUAGE sql\nBEGIN ATOMIC\n  SELECT CASE WHEN a > 0 THEN 1 ELSE 0 END;\n  SELECT 2;\nEND;\nSELECT g(1);";
        let st = texts(atomic, p);
        assert_eq!(st.len(), 2);
        assert!(st[0].ends_with("SELECT 2;\nEND"));
        assert_eq!(
            texts("/* a /* b; */ c; */ SELECT 1; SELECT 2", p),
            ["/* a /* b; */ c; */ SELECT 1", "SELECT 2"]
        );
        assert_eq!(
            texts("SELECT 'C:\\'; SELECT 2", p),
            ["SELECT 'C:\\'", "SELECT 2"]
        );
        assert_eq!(
            texts("SELECT E'it\\'s; x'; SELECT 2", p),
            ["SELECT E'it\\'s; x'", "SELECT 2"]
        );
    }

    #[test]
    fn sqlite() {
        let l = Dialect::Sqlite;
        let src = "CREATE TRIGGER t AFTER INSERT ON a\nBEGIN\n  UPDATE b SET x = CASE WHEN new.y THEN 1 ELSE 2 END;\n  INSERT INTO c VALUES ('end;');\nEND;\nCREATE TEMP TRIGGER IF NOT EXISTS u BEFORE DELETE ON a BEGIN SELECT 1; END;\nSELECT 1;";
        let st = texts(src, l);
        assert_eq!(st.len(), 3);
        assert!(st[0].ends_with("VALUES ('end;');\nEND"));
        assert_eq!(st[2], "SELECT 1");
        assert_eq!(
            texts(
                "CREATE TABLE trigger_log (x); BEGIN; INSERT INTO t VALUES (1); END;",
                l
            ),
            [
                "CREATE TABLE trigger_log (x)",
                "BEGIN",
                "INSERT INTO t VALUES (1)",
                "END"
            ]
        );
    }

    /// A reader that hands out a few bytes at a time.
    struct Trickle<'a>(&'a [u8], usize);
    impl Read for Trickle<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.1.min(self.0.len()).min(buf.len());
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    #[test]
    fn streaming_matches_whole_text() {
        let src = "-- dump\nSET NAMES utf8mb4; -- trailing\nDELIMITER $$\nCREATE PROCEDURE p()\nBEGIN\n  SELECT '中文;😀';\nEND$$\nDELIMITER ;\nINSERT INTO t VALUES (1,'a\nb'),(2,'c;d');\n# done\nSELECT 3";
        let whole = texts(src, Dialect::Mysql);
        for step in [1, 2, 3, 7, 64, 1 << 20] {
            let r = StatementReader::new(Trickle(src.as_bytes(), step), Dialect::Mysql)
                .with_chunk(step);
            let got: Vec<Statement> = r.collect::<io::Result<_>>().unwrap();
            let texts: Vec<&str> = got.iter().map(|s| s.text.as_str()).collect();
            assert_eq!(texts, whole, "step {step}");
            let lines: Vec<u64> = got.iter().map(|s| s.line).collect();
            assert_eq!(lines, [1, 4, 9, 11], "step {step}");
        }
    }

    #[test]
    fn streams_a_large_file_in_linear_time() {
        let mut src = String::new();
        // One statement of ~3 MB, then many small ones.
        src.push_str("INSERT INTO t VALUES ");
        for i in 0..200_000 {
            if i > 0 {
                src.push_str(",\n");
            }
            src.push_str(&format!("({i}, 'x')"));
        }
        src.push_str(";\n");
        for i in 0..10_000 {
            src.push_str(&format!("SELECT {i};\n"));
        }
        let started = std::time::Instant::now();
        let r =
            StatementReader::new(Trickle(src.as_bytes(), 4096), Dialect::Postgres).with_chunk(4096);
        let all: Vec<Statement> = r.collect::<io::Result<_>>().unwrap();
        assert_eq!(all.len(), 10_001);
        assert!(started.elapsed().as_secs() < 5);
    }
}
