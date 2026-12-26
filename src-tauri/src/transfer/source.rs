//! Files to import: CSV / TSV (any encoding), Excel (a sheet), JSON (an array of objects)
//! and JSON Lines. Rows come out as text fields (`None` = NULL), the same for every format,
//! read in a streaming way so a large file never sits in memory.
//!
//! The preview reads the first rows, detects encoding, delimiter and header, and infers
//! column types; everything it detects can be overridden in the wizard and is sent back in
//! [`FileSpec`].

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

use super::csv::{self as csvfmt, CsvReader, Field};
use super::encoding::{self, Counting, DecodeReader, Pick};
use super::infer::{DateFormat, Infer, Inferred};
use super::job::Job;
use super::xlsx::{self, XlCell};
use crate::error::{DbError, DbResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileFormat {
    Csv,
    Tsv,
    Xlsx,
    Json,
    Jsonl,
}

impl FileFormat {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        Some(match ext.as_str() {
            "csv" | "txt" => FileFormat::Csv,
            "tsv" | "tab" => FileFormat::Tsv,
            "xlsx" | "xlsm" | "xls" | "ods" => FileFormat::Xlsx,
            "json" => FileFormat::Json,
            "jsonl" | "ndjson" => FileFormat::Jsonl,
            _ => return None,
        })
    }

    fn is_text(self) -> bool {
        matches!(self, FileFormat::Csv | FileFormat::Tsv)
    }
}

/// How to read a file (detected by the preview, adjusted by the user).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileSpec {
    pub path: String,
    pub format: FileFormat,
    /// Encoding label (`utf-8`, `gb18030`…); CSV / TSV / JSON.
    #[serde(default)]
    pub encoding: Option<String>,
    /// `encoding` came from the preview, which reads only the start of the file; not set when
    /// the user chose it.
    #[serde(default)]
    pub encoding_auto: bool,
    /// Text that isn't ASCII was among the rows and names the preview showed, read in
    /// `encoding`: only then has anybody seen that it is right.
    #[serde(default)]
    pub encoding_seen: bool,
    /// CSV / TSV field delimiter (one ASCII character).
    #[serde(default)]
    pub delimiter: Option<String>,
    /// Quote character; empty = no quoting.
    #[serde(default)]
    pub quote: Option<String>,
    /// The first row holds column names (CSV / TSV / Excel).
    #[serde(default = "yes")]
    pub header: bool,
    /// Excel sheet.
    #[serde(default)]
    pub sheet: Option<String>,
}

impl FileSpec {
    /// Before an import writes anything: reads the whole file once, decides its encoding and
    /// puts it in the spec (see [`encoding::settle`]). `names`: the columns as the preview
    /// showed them. Returns a line for the summary.
    pub async fn settle_encoding(&mut self, names: &[String], job: &Arc<Job>) -> DbResult<Option<String>> {
        if self.format == FileFormat::Xlsx {
            return Ok(None);
        }
        let pick = match Pick::of(self.encoding.as_deref(), self.encoding_auto) {
            Pick::Seen(_) if !self.encoding_seen => Pick::Auto,
            p => p,
        };
        let found = encoding::settle(Path::new(&self.path), pick, false, true, job).await;
        if let Pick::Seen(seen) = pick {
            let enc = match &found {
                Ok(enc) => Some(*enc),
                // (A question whether it is GBK.)
                Err(e) if e.code.as_deref() == Some("FILE_ENCODING_CONFIRM") => Some(encoding_rs::GB18030),
                Err(_) => None,
            };
            // The columns were matched by names read in another encoding.
            let differs = enc.filter(|e| encoding::label_of(seen) != encoding::label_of(e));
            if let Some(enc) = differs.filter(|_| names.iter().any(|n| !n.is_ascii())) {
                let name = encoding::name_of(enc);
                return Err(DbError::query(tr!(
                    TRANSFER_ENCODING_PREVIEW_DIFFERS,
                    seen = encoding::name_of(seen),
                    encoding = name
                ))
                .with_code("FILE_ENCODING")
                .with_hint(tr!(TRANSFER_ENCODING_PREVIEW_DIFFERS_HINT, encoding = name)));
            }
        }
        let enc = found?;
        self.encoding = Some(encoding::label_of(enc).to_owned());
        self.encoding_auto = false;
        Ok(encoding::note(enc))
    }
}

fn yes() -> bool {
    true
}

/// One row of the file: fields by column (`None` = NULL / empty cell / missing key).
#[derive(Debug, Clone, PartialEq)]
pub struct SourceRow {
    /// 1-based line (CSV), row (Excel) or record number (JSON) for error reports.
    pub line: u64,
    pub values: Vec<Option<String>>,
    /// Fields beyond the header (CSV / Excel): a broken row.
    pub extra: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewColumn {
    pub name: String,
    pub inferred: Inferred,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    /// The spec as detected (or as asked), ready to be sent back.
    pub spec: FileSpec,
    /// Encoding that was detected (whatever the spec now says).
    pub detected_encoding: Option<String>,
    pub bom: bool,
    pub sheets: Vec<String>,
    pub columns: Vec<PreviewColumn>,
    /// First rows (after the header).
    pub rows: Vec<Vec<Option<String>>>,
    /// More rows than shown.
    pub more: bool,
    pub file_size: u64,
    /// The inference saw every row (small file); otherwise types need room to grow.
    pub sampled_all: bool,
    /// Things worth knowing (`第 3 行比表头多 2 个字段`).
    pub warnings: Vec<String>,
}

/// Rows shown in the preview, and rows read to infer types.
pub const PREVIEW_ROWS: usize = 50;
const INFER_ROWS: usize = 1000;

fn open_err(path: &Path, e: std::io::Error) -> DbError {
    DbError::query(tr!(TRANSFER_CANT_OPEN_PATH_E, path = path.display(), e))
}

fn ascii_char(s: Option<&str>, what: &str) -> DbResult<Option<u8>> {
    match s {
        None | Some("") => Ok(None),
        Some("\\t") => Ok(Some(b'\t')),
        Some(s) if s.len() == 1 && s.is_ascii() => Ok(Some(s.as_bytes()[0])),
        Some(s) => Err(DbError::query(tr!(
            TRANSFER_WHAT_MUST_SINGLE_ASCII_CHARACTER,
            what,
            s
        ))),
    }
}

/// Reads the start of the file and fills in what the spec leaves open. `guess`: first look
/// at the file, so whether it has a header row is guessed too.
pub fn preview(mut spec: FileSpec, date_format: DateFormat, guess: bool) -> DbResult<Preview> {
    let path = Path::new(&spec.path).to_owned();
    let meta = std::fs::metadata(&path).map_err(|e| open_err(&path, e))?;
    if !meta.is_file() {
        return Err(DbError::query(tr!(
            TRANSFER_NOT_FILE_PATH,
            path = path.display()
        )));
    }
    let mut detected_encoding = None;
    let mut bom = false;
    let mut sheets = Vec::new();
    if spec.format.is_text() || matches!(spec.format, FileFormat::Json | FileFormat::Jsonl) {
        let mut sample = vec![0u8; 64 * 1024];
        let mut f = File::open(&path).map_err(|e| open_err(&path, e))?;
        let n = read_full(&mut f, &mut sample).map_err(|e| open_err(&path, e))?;
        sample.truncate(n);
        let d = encoding::detect(&sample);
        detected_encoding = Some(encoding::label_of(d.encoding).to_owned());
        bom = d.bom;
        let asked = spec.encoding.as_deref().filter(|_| !spec.encoding_auto);
        let asked = asked.and_then(encoding::by_label);
        spec.encoding_auto = asked.is_none();
        let enc = asked.unwrap_or(d.encoding);
        spec.encoding = Some(encoding::label_of(enc).to_owned());
        if spec.format.is_text() {
            let text = encoding::decode_all(enc, &sample);
            if spec.delimiter.as_deref().unwrap_or("").is_empty() {
                let d = csvfmt::sniff_delimiter(&text, spec.format == FileFormat::Tsv);
                spec.delimiter = Some(if d == b'\t' {
                    "\\t".into()
                } else {
                    (d as char).to_string()
                });
            }
            if spec.quote.is_none() {
                spec.quote = Some("\"".into());
            }
        }
    }
    if spec.format == FileFormat::Xlsx {
        sheets = xlsx::sheet_names(&path)?;
        if spec.sheet.as_ref().is_none_or(|s| !sheets.contains(s)) {
            spec.sheet = sheets.first().cloned();
        }
    }

    // Header detection for CSV / TSV: from the raw first records.
    let mut warnings = Vec::new();
    let mut header_names: Vec<String> = Vec::new();
    let mut rows: Vec<Vec<Option<String>>> = Vec::new();
    let mut more = false;
    let mut infer: Vec<Infer> = Vec::new();
    let mut extra_rows = 0u64;
    if guess && (spec.format.is_text() || spec.format == FileFormat::Xlsx) {
        spec.header = guess_header(&spec)?;
    }

    let mut names_from_json: Vec<String> = Vec::new();
    let mut count = 0usize;
    rows_of(
        &spec,
        &path,
        None,
        Bad::Show,
        &mut |names, row| {
            if header_names.is_empty() && !names.is_empty() {
                header_names = names.to_vec();
            }
            if infer.len() < row.values.len() {
                infer.resize_with(row.values.len(), Infer::new);
            }
            if row.extra > 0 {
                extra_rows += 1;
                if warnings.len() < 3 {
                    warnings.push(tr!(
                        TRANSFER_LINE_LINE_HAS_EXTRA_MORE,
                        line = row.line,
                        extra = row.extra
                    ));
                }
            }
            for (i, v) in row.values.iter().enumerate() {
                if let Some(v) = v {
                    infer[i].add(v, false, date_format);
                }
            }
            count += 1;
            if rows.len() < PREVIEW_ROWS {
                rows.push(row.values);
            } else {
                more = true;
            }
            Ok(count < INFER_ROWS)
        },
        &mut names_from_json,
    )?;
    if extra_rows > 3 {
        warnings.push(tr!(TRANSFER_EXTRA_ROWS_ROWS_HAVE_MORE, extra_rows, count));
    }
    if header_names.is_empty() {
        header_names = names_from_json;
    }
    let width = header_names.len().max(infer.len());
    infer.resize_with(width, Infer::new);
    let columns = (0..width)
        .map(|i| PreviewColumn {
            name: header_names
                .get(i)
                .cloned()
                .unwrap_or_else(|| format!("column{}", i + 1)),
            inferred: infer[i].result(),
        })
        .collect();
    for r in &mut rows {
        r.resize(width, None);
    }
    let shown = header_names.iter().chain(rows.iter().flatten().flatten());
    spec.encoding_seen = shown.into_iter().any(|s| !s.is_ascii());
    Ok(Preview {
        spec,
        detected_encoding,
        bom,
        sheets,
        columns,
        rows,
        more,
        file_size: meta.len(),
        sampled_all: count < INFER_ROWS,
        warnings,
    })
}

/// Guesses whether the first row is a header (first preview of a CSV / Excel file).
pub fn guess_header(spec: &FileSpec) -> DbResult<bool> {
    let path = Path::new(&spec.path);
    let mut first: Vec<Vec<Field>> = Vec::new();
    for_each_record(spec, path, None, Bad::Show, &mut |rec| {
        first.push(rec);
        Ok(first.len() < 20)
    })?;
    Ok(csvfmt::sniff_header(&first))
}

fn read_full(f: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let k = f.read(&mut buf[n..])?;
        if k == 0 {
            break;
        }
        n += k;
    }
    Ok(n)
}

/// What happens to bytes that aren't valid in the file's encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bad {
    /// Shown as U+FFFD (a preview).
    Show,
    /// The file is refused (an import).
    Refuse,
}

impl Bad {
    fn reader<R: Read>(self, inner: R, enc: &'static encoding_rs::Encoding) -> DecodeReader<R> {
        match self {
            Bad::Show => DecodeReader::lenient(inner, enc),
            Bad::Refuse => DecodeReader::new(inner, enc),
        }
    }
}

/// Raw records of a CSV / TSV / Excel file (header included). `f` returns whether to go on.
fn for_each_record(
    spec: &FileSpec,
    path: &Path,
    counter: Option<Arc<AtomicU64>>,
    bad: Bad,
    f: &mut dyn FnMut(Vec<Field>) -> DbResult<bool>,
) -> DbResult<()> {
    match spec.format {
        FileFormat::Csv | FileFormat::Tsv => {
            let enc = spec
                .encoding
                .as_deref()
                .and_then(encoding::by_label)
                .unwrap_or(encoding_rs::UTF_8);
            let delim = ascii_char(spec.delimiter.as_deref(), trs!(TRANSFER_DELIMITER))?.unwrap_or(
                if spec.format == FileFormat::Tsv {
                    b'\t'
                } else {
                    b','
                },
            );
            let quote = match spec.quote.as_deref() {
                None => Some(b'"'),
                q => ascii_char(q, trs!(TRANSFER_QUOTE))?,
            };
            let file = File::open(path).map_err(|e| open_err(path, e))?;
            let mut counting = Counting::new(file);
            if let Some(c) = counter {
                counting.read = c;
            }
            let reader = BufReader::with_capacity(256 * 1024, bad.reader(counting, enc));
            let mut csv = CsvReader::new(reader, delim, quote);
            while let Some(rec) = csv
                .next_record()
                .map_err(|e| DbError::query(tr!(TRANSFER_COULDNT_READ_FILE_E, e)))?
            {
                if !f(rec)? {
                    break;
                }
            }
            Ok(())
        }
        FileFormat::Xlsx => {
            let sheet = spec.sheet.clone().unwrap_or_default();
            let mut err = None;
            xlsx::read_rows(path, &sheet, |cells| {
                let rec = cells
                    .into_iter()
                    .map(|c| match c {
                        // An empty cell reads as NULL, like an empty CSV field.
                        XlCell::Empty => Field {
                            text: String::new(),
                            quoted: false,
                        },
                        other => Field {
                            text: other.text().unwrap_or_default(),
                            quoted: true,
                        },
                    })
                    .collect();
                match f(rec) {
                    Ok(go) => go,
                    Err(e) => {
                        err = Some(e);
                        false
                    }
                }
            })?;
            err.map_or(Ok(()), Err)
        }
        _ => Err(DbError::internal(trs!(TRANSFER_NOT_SPREADSHEET_FILE))),
    }
}

/// Reads data rows (after the header) of any format. `f` gets the column names (from the
/// header, or the keys of the first JSON objects) and each row; it returns whether to go on.
/// `json_names` collects the keys seen in JSON files, in order of first appearance.
pub fn read_rows(
    spec: &FileSpec,
    path: &Path,
    counter: Option<Arc<AtomicU64>>,
    f: &mut dyn FnMut(&[String], SourceRow) -> DbResult<bool>,
    json_names: &mut Vec<String>,
) -> DbResult<()> {
    rows_of(spec, path, counter, Bad::Refuse, f, json_names)
}

fn rows_of(
    spec: &FileSpec,
    path: &Path,
    counter: Option<Arc<AtomicU64>>,
    bad: Bad,
    f: &mut dyn FnMut(&[String], SourceRow) -> DbResult<bool>,
    json_names: &mut Vec<String>,
) -> DbResult<()> {
    match spec.format {
        FileFormat::Csv | FileFormat::Tsv | FileFormat::Xlsx => {
            let mut names: Vec<String> = Vec::new();
            let mut first = true;
            let mut n = 0u64;
            let header = spec.header;
            let xl = spec.format == FileFormat::Xlsx;
            for_each_record(spec, path, counter, bad, &mut |rec| {
                n += 1;
                if first {
                    first = false;
                    if header {
                        names =
                            unique_names(rec.iter().map(|f| f.text.trim().to_owned()).collect());
                        return Ok(true);
                    }
                    names = (1..=rec.len()).map(|i| format!("column{i}")).collect();
                }
                let width = names.len();
                // Excel rows drop trailing empty cells; CSV rows may be short too: NULLs.
                let extra = rec
                    .iter()
                    .skip(width)
                    .filter(|f| !f.text.is_empty() || f.quoted)
                    .count();
                let mut values: Vec<Option<String>> = rec
                    .into_iter()
                    .take(width)
                    .map(|fld| {
                        if fld.text.is_empty() && !fld.quoted {
                            None
                        } else {
                            Some(fld.text)
                        }
                    })
                    .collect();
                if xl {
                    for v in values.iter_mut() {
                        if v.as_deref() == Some("") {
                            *v = None;
                        }
                    }
                }
                values.resize(width, None);
                f(
                    &names,
                    SourceRow {
                        line: n,
                        values,
                        extra,
                    },
                )
            })
        }
        FileFormat::Json | FileFormat::Jsonl => read_json(spec, path, counter, bad, f, json_names),
    }
}

/// Column names made unique and non-empty (`id`, `id_2`, `column3`).
pub fn unique_names(raw: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    raw.into_iter()
        .enumerate()
        .map(|(i, n)| {
            let base = if n.is_empty() {
                format!("column{}", i + 1)
            } else {
                n
            };
            let mut name = base.clone();
            let mut k = 2;
            while !seen.insert(name.to_lowercase()) {
                name = format!("{base}_{k}");
                k += 1;
            }
            name
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------------------------

/// An object's members with their raw JSON text (numbers keep every digit).
struct RawRow(Vec<(String, Box<RawValue>)>);

impl<'de> Deserialize<'de> for RawRow {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = RawRow;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(trs!(TRANSFER_JSON_OBJECT))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RawRow, A::Error> {
                let mut out = Vec::new();
                while let Some((k, v)) = map.next_entry::<String, Box<RawValue>>()? {
                    out.push((k, v));
                }
                Ok(RawRow(out))
            }
        }
        d.deserialize_map(V)
    }
}

/// A JSON member as import text: strings unquoted, numbers exactly as written, objects and
/// arrays as JSON text, `null` as NULL.
pub fn json_field(raw: &RawValue) -> Option<String> {
    let t = raw.get().trim();
    match t.as_bytes().first() {
        None => None,
        Some(b'n') if t == "null" => None,
        Some(b'"') => serde_json::from_str::<String>(t).ok(),
        _ => Some(t.to_owned()),
    }
}

/// Stops a streaming read early (preview): not an error.
const STOP: &str = "\u{0}stop";

fn read_json(
    spec: &FileSpec,
    path: &Path,
    counter: Option<Arc<AtomicU64>>,
    bad: Bad,
    f: &mut dyn FnMut(&[String], SourceRow) -> DbResult<bool>,
    names: &mut Vec<String>,
) -> DbResult<()> {
    let enc = spec
        .encoding
        .as_deref()
        .and_then(encoding::by_label)
        .unwrap_or(encoding_rs::UTF_8);
    let file = File::open(path).map_err(|e| open_err(path, e))?;
    let mut counting = Counting::new(file);
    if let Some(c) = counter {
        counting.read = c;
    }
    let reader = BufReader::with_capacity(256 * 1024, bad.reader(counting, enc));
    let mut index: std::collections::HashMap<String, usize> = names
        .iter()
        .cloned()
        .enumerate()
        .map(|(i, n)| (n, i))
        .collect();
    let mut n = 0u64;
    let mut failure: Option<DbError> = None;
    let mut handle = |row: RawRow, names: &mut Vec<String>| -> bool {
        n += 1;
        let mut values: Vec<Option<String>> = vec![None; names.len()];
        for (k, v) in row.0 {
            let i = match index.get(&k) {
                Some(i) => *i,
                None => {
                    names.push(k.clone());
                    index.insert(k, names.len() - 1);
                    values.push(None);
                    names.len() - 1
                }
            };
            if i >= values.len() {
                values.resize(i + 1, None);
            }
            values[i] = json_field(&v);
        }
        match f(
            names,
            SourceRow {
                line: n,
                values,
                extra: 0,
            },
        ) {
            Ok(go) => go,
            Err(e) => {
                failure = Some(e);
                false
            }
        }
    };

    if spec.format == FileFormat::Jsonl {
        for (i, line) in reader.lines().enumerate() {
            let line_no = i + 1;
            let line = line.map_err(|e| DbError::query(tr!(TRANSFER_COULDNT_READ_FILE_E, e)))?;
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            let row: RawRow = serde_json::from_str(t)
                .map_err(|e| DbError::query(tr!(TRANSFER_LINE_LINE_NO_ISNT_JSON, line_no, e)))?;
            if !handle(row, names) {
                break;
            }
        }
        return failure.map_or(Ok(()), Err);
    }

    // An array of objects, element by element.
    struct Rows<'a, F: FnMut(RawRow) -> bool>(&'a mut F);
    impl<'de, F: FnMut(RawRow) -> bool> DeserializeSeed<'de> for Rows<'_, F> {
        type Value = ();
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
            d.deserialize_seq(self)
        }
    }
    impl<'de, F: FnMut(RawRow) -> bool> Visitor<'de> for Rows<'_, F> {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str(trs!(TRANSFER_ARRAY_OBJECTS))
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while let Some(row) = seq.next_element::<RawRow>()? {
                if !(self.0)(row) {
                    return Err(serde::de::Error::custom(STOP));
                }
            }
            Ok(())
        }
    }
    let mut de = serde_json::Deserializer::from_reader(reader);
    let mut cb = |row: RawRow| handle(row, names);
    let r = Rows(&mut cb).deserialize(&mut de);
    if let Some(e) = failure {
        return Err(e);
    }
    match r {
        Ok(()) => Ok(()),
        Err(e) if e.to_string().starts_with(STOP) => Ok(()),
        Err(e) => Err(DbError::query(tr!(
            TRANSFER_JSON_FILE_FORMAT_WRONG_LINE,
            line = e.line(),
            column = e.column(),
            e
        ))
        .with_hint(trs!(TRANSFER_SUPPORTS_ARRAY_OBJECTS_ONE_OBJECT))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file in a temporary directory of its own, removed with it when dropped.
    struct TmpFile(std::path::PathBuf);

    impl std::ops::Deref for TmpFile {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TmpFile {
        fn drop(&mut self) {
            if let Some(dir) = self.0.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    fn tmp(name: &str, bytes: &[u8]) -> TmpFile {
        let dir = std::env::temp_dir().join(format!("dbclient-src-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        TmpFile(p)
    }

    fn spec(path: &Path, format: FileFormat) -> FileSpec {
        FileSpec {
            path: path.display().to_string(),
            format,
            encoding: None,
            encoding_auto: false,
            encoding_seen: false,
            delimiter: None,
            quote: None,
            header: true,
            sheet: None,
        }
    }

    #[test]
    fn gbk_csv_preview() {
        let (bytes, _, _) =
            encoding_rs::GBK.encode("编号;姓名;金额\r\n1;张三;12.50\r\n2;\"李;四\";\r\n");
        let p = tmp("gbk.csv", &bytes);
        let pv = preview(spec(&p, FileFormat::Csv), DateFormat::Auto, true).unwrap();
        assert!(pv.spec.header);
        assert_eq!(pv.detected_encoding.as_deref(), Some("gb18030"));
        assert_eq!(pv.spec.delimiter.as_deref(), Some(";"));
        let names: Vec<&str> = pv.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["编号", "姓名", "金额"]);
        assert_eq!(
            pv.rows[1],
            vec![Some("2".into()), Some("李;四".into()), None]
        );
        assert_eq!(pv.columns[0].inferred, Inferred::Int);
        assert_eq!(
            pv.columns[2].inferred,
            Inferred::Decimal {
                precision: 4,
                scale: 2
            }
        );
    }

    #[test]
    fn json_keeps_digits_and_order() {
        let p = tmp(
            "a.json",
            br#"[{"id": 9223372036854775807, "price": 12345678901234567890.123456789, "name": "x"},
                {"name": null, "tags": [1, 2], "extra": {"a": 1}}]"#,
        );
        let mut names = Vec::new();
        let mut rows = Vec::new();
        read_rows(
            &spec(&p, FileFormat::Json),
            &p,
            None,
            &mut |_, r| {
                rows.push(r.values);
                Ok(true)
            },
            &mut names,
        )
        .unwrap();
        assert_eq!(names, ["id", "price", "name", "tags", "extra"]);
        assert_eq!(rows[0][0].as_deref(), Some("9223372036854775807"));
        assert_eq!(
            rows[0][1].as_deref(),
            Some("12345678901234567890.123456789")
        );
        assert_eq!(rows[1][2], None);
        assert_eq!(rows[1][3].as_deref(), Some("[1, 2]"));
        // Stopping early is not an error.
        let mut n = 0;
        read_rows(
            &spec(&p, FileFormat::Json),
            &p,
            None,
            &mut |_, _| {
                n += 1;
                Ok(false)
            },
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn json_lines_and_errors() {
        let p = tmp(
            "a.jsonl",
            "{\"a\": \"中文😀\"}\n\n{\"a\": 2, \"b\": true}\n".as_bytes(),
        );
        let mut names = Vec::new();
        let mut rows = Vec::new();
        read_rows(
            &spec(&p, FileFormat::Jsonl),
            &p,
            None,
            &mut |_, r| {
                rows.push(r.values);
                Ok(true)
            },
            &mut names,
        )
        .unwrap();
        assert_eq!(
            rows,
            vec![
                vec![Some("中文😀".into())],
                vec![Some("2".into()), Some("true".into())]
            ]
        );
        let bad = tmp("bad.json", b"{\"a\": 1}");
        let e = read_rows(
            &spec(&bad, FileFormat::Json),
            &bad,
            None,
            &mut |_, _| Ok(true),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(e.message.contains("JSON"), "{e:?}");
    }

    #[test]
    fn csv_null_and_quoted_empty() {
        let p = tmp("n.csv", b"a,b,c\n1,,\"\"\n2,x\n3,y,z,extra\n");
        let mut rows = Vec::new();
        read_rows(
            &spec(&p, FileFormat::Csv),
            &p,
            None,
            &mut |_, r| {
                rows.push((r.values, r.extra));
                Ok(true)
            },
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(rows[0].0, vec![Some("1".into()), None, Some(String::new())]);
        assert_eq!(rows[1].0, vec![Some("2".into()), Some("x".into()), None]);
        assert_eq!(rows[2].1, 1);
    }
}
