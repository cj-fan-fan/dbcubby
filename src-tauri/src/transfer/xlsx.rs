//! Excel (.xlsx): a streaming writer (rust_xlsxwriter in constant-memory mode: rows go to a
//! temporary file as they are written) and a reader (calamine, cell by cell).
//!
//! Writing: numbers stay numbers and dates become Excel dates, but an integer or decimal
//! with more than 15 significant digits is written as text — Excel keeps only 15 and would
//! silently change it. A sheet holds at most 1,048,576 rows; longer results continue on
//! more sheets ("orders", "orders (2)", …), each with the header row.

use std::io::{Read, Seek};
use std::path::{Path, PathBuf};

use rust_xlsxwriter::{ExcelDateTime, Format, Workbook, Worksheet, XlsxError};

use super::value::{significant_digits, XColumn, XType, XValue};
use crate::error::{DbError, DbResult};

/// Rows of a worksheet, the header included.
pub const MAX_ROWS: u32 = 1_048_576;
/// Columns of a worksheet.
pub const MAX_COLS: usize = 16_384;
/// Characters of a cell.
pub const MAX_CELL_CHARS: usize = 32_767;
/// Digits Excel keeps of a number.
pub const EXCEL_DIGITS: usize = 15;

fn xerr(e: XlsxError) -> DbError {
    DbError::internal(tr!(TRANSFER_COULDNT_WRITE_EXCEL_FILE_E, e))
}

struct Formats {
    bold: Format,
    date: Format,
    datetime: Format,
    datetime_ms: Format,
    time: Format,
    /// `0.0`, `0.00`, … for decimals with that many digits after the point.
    scaled: Vec<Format>,
}

pub struct XlsxWriter {
    wb: Workbook,
    path: PathBuf,
    base_name: String,
    columns: Vec<XColumn>,
    formats: Formats,
    /// Index of the sheet being written and its next row.
    sheet: usize,
    row: u32,
    /// Rows a sheet takes (header included); a test can make it small.
    rows_per_sheet: u32,
    /// Cells cut to Excel's 32,767 characters.
    pub truncated_cells: u64,
    /// Numbers written as text because Excel would lose digits.
    pub big_numbers_as_text: u64,
    pub sheet_names: Vec<String>,
    /// Started at least one sheet (`start_table`).
    started: bool,
}

impl XlsxWriter {
    pub fn new(path: &Path) -> DbResult<Self> {
        let mut wb = Workbook::new();
        // Temporary row files go next to the system's other temporary files.
        wb.set_tempdir(std::env::temp_dir()).map_err(xerr)?;
        let scaled = (1..=10)
            .map(|n| Format::new().set_num_format(format!("0.{}", "0".repeat(n))))
            .collect();
        Ok(Self {
            wb,
            path: path.to_owned(),
            base_name: String::new(),
            columns: Vec::new(),
            formats: Formats {
                bold: Format::new().set_bold(),
                date: Format::new().set_num_format("yyyy-mm-dd"),
                datetime: Format::new().set_num_format("yyyy-mm-dd hh:mm:ss"),
                datetime_ms: Format::new().set_num_format("yyyy-mm-dd hh:mm:ss.000"),
                time: Format::new().set_num_format("hh:mm:ss"),
                scaled,
            },
            sheet: 0,
            row: 0,
            rows_per_sheet: MAX_ROWS,
            truncated_cells: 0,
            big_numbers_as_text: 0,
            sheet_names: Vec::new(),
            started: false,
        })
    }

    #[cfg(test)]
    pub fn with_rows_per_sheet(mut self, n: u32) -> Self {
        self.rows_per_sheet = n;
        self
    }

    /// Starts the first sheet of a result named `name` (a table name; made a valid sheet name).
    pub fn start_table(&mut self, name: &str, columns: &[XColumn]) -> DbResult<()> {
        if columns.len() > MAX_COLS {
            return Err(DbError::query(tr!(
                TRANSFER_RESULT_HAS_COLUMNS_COUNT_COLUMNS,
                columns_count = columns.len(),
                MAX_COLS
            ))
            .with_hint(trs!(TRANSFER_USE_CSV_INSTEAD_SELECT_ONLY)));
        }
        self.base_name = sheet_name(name);
        self.columns = columns.to_vec();
        self.new_sheet()
    }

    fn new_sheet(&mut self) -> DbResult<()> {
        let n = self
            .sheet_names
            .iter()
            .filter(|s| s.starts_with(&self.base_name))
            .count();
        let name = if n == 0 {
            unique_name(&self.sheet_names, &self.base_name)
        } else {
            unique_name(&self.sheet_names, &suffixed(&self.base_name, n + 1))
        };
        let ws = self.wb.add_worksheet_with_constant_memory().map_err(xerr)?;
        ws.set_name(&name).map_err(xerr)?;
        for (i, c) in self.columns.iter().enumerate() {
            let col = i as u16;
            ws.set_column_width(col, column_width(c)).map_err(xerr)?;
            ws.write_string_with_format(0, col, &c.name, &self.formats.bold)
                .map_err(xerr)?;
        }
        ws.set_freeze_panes(1, 0).map_err(xerr)?;
        self.sheet = self.wb.worksheets().len() - 1;
        self.sheet_names.push(name);
        self.row = 1;
        self.started = true;
        Ok(())
    }

    pub fn write_row(&mut self, row: &[XValue]) -> DbResult<()> {
        if self.row >= self.rows_per_sheet {
            self.new_sheet()?;
        }
        let r = self.row;
        let ws = self.wb.worksheet_from_index(self.sheet).map_err(xerr)?;
        for (i, v) in row.iter().enumerate() {
            let c = i as u16;
            write_cell(
                ws,
                &self.formats,
                r,
                c,
                v,
                &mut self.truncated_cells,
                &mut self.big_numbers_as_text,
            )
            .map_err(xerr)?;
        }
        self.row += 1;
        Ok(())
    }

    /// Writes the file (the zip is assembled from the temporary row files).
    pub fn finish(mut self) -> DbResult<Vec<String>> {
        if !self.started {
            self.wb.add_worksheet().set_name("Sheet1").map_err(xerr)?;
        }
        self.wb.save(&self.path).map_err(xerr)?;
        Ok(self.sheet_names)
    }
}

fn write_cell(
    ws: &mut Worksheet,
    f: &Formats,
    r: u32,
    c: u16,
    v: &XValue,
    truncated: &mut u64,
    big: &mut u64,
) -> Result<(), XlsxError> {
    let mut text = |ws: &mut Worksheet, s: &str| -> Result<(), XlsxError> {
        // Excel counts UTF-16 units (an emoji is two).
        if s.encode_utf16().count() > MAX_CELL_CHARS {
            *truncated += 1;
            let mut units = 0;
            let cut: String = s
                .chars()
                .take_while(|ch| {
                    units += ch.len_utf16();
                    units <= MAX_CELL_CHARS
                })
                .collect();
            ws.write_string(r, c, cut)?;
        } else {
            ws.write_string(r, c, s)?;
        }
        Ok(())
    };
    match v {
        XValue::Null => {}
        XValue::Bool(b) => {
            ws.write_boolean(r, c, *b)?;
        }
        XValue::Int(i) => {
            if significant_digits(&i.to_string()) > EXCEL_DIGITS {
                *big += 1;
                ws.write_string(r, c, i.to_string())?;
            } else {
                ws.write_number(r, c, *i as f64)?;
            }
        }
        XValue::UInt(u) => {
            if significant_digits(&u.to_string()) > EXCEL_DIGITS {
                *big += 1;
                ws.write_string(r, c, u.to_string())?;
            } else {
                ws.write_number(r, c, *u as f64)?;
            }
        }
        XValue::Float(x) => {
            if x.is_finite() {
                ws.write_number(r, c, *x)?;
            } else {
                text(ws, &super::value::float_text(*x))?;
            }
        }
        XValue::Decimal(s) => match s.parse::<f64>() {
            Ok(x) if x.is_finite() && significant_digits(s) <= EXCEL_DIGITS => {
                let scale = s.split_once('.').map(|(_, frac)| frac.len()).unwrap_or(0);
                if (1..=10).contains(&scale) && !s.contains(['e', 'E']) {
                    ws.write_number_with_format(r, c, x, &f.scaled[scale - 1])?;
                } else {
                    ws.write_number(r, c, x)?;
                }
            }
            _ => {
                *big += 1;
                text(ws, s)?;
            }
        },
        XValue::Date(s) => match excel_datetime(s) {
            Some(d) => {
                ws.write_datetime_with_format(r, c, &d, &f.date)?;
            }
            None => text(ws, s)?,
        },
        XValue::DateTime(s) | XValue::DateTimeTz(s) => {
            let local = strip_zone(s);
            match excel_datetime(&local) {
                Some(d) => {
                    let fmt = if local.contains('.') {
                        &f.datetime_ms
                    } else {
                        &f.datetime
                    };
                    ws.write_datetime_with_format(r, c, &d, fmt)?;
                }
                None => text(ws, s)?,
            }
        }
        XValue::Time(s) => match excel_datetime(s) {
            Some(d) if !s.contains(['+', '-']) => {
                ws.write_datetime_with_format(r, c, &d, &f.time)?;
            }
            _ => text(ws, s)?,
        },
        XValue::Text(s) | XValue::Json(s) => text(ws, s)?,
        XValue::Bytes(b) => text(ws, &super::value::hex_text(b))?,
    }
    Ok(())
}

/// `2024-01-02 03:04:05.123` → Excel's date-time, `None` when Excel cannot hold it exactly
/// (before 1900, MySQL's zero dates, digits beyond milliseconds): then it is written as text.
fn excel_datetime(s: &str) -> Option<ExcelDateTime> {
    let s = s.trim().replacen('T', " ", 1);
    let s = match s.split_once('.') {
        Some((head, frac)) => {
            let digits: String = frac.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.len() > 3 && digits[3..].bytes().any(|b| b != b'0') {
                return None;
            }
            let digits: String = digits.chars().take(3).collect();
            if digits.is_empty() {
                head.to_owned()
            } else {
                format!("{head}.{digits}")
            }
        }
        None => s,
    };
    if s.starts_with("0000") {
        return None;
    }
    ExcelDateTime::parse_from_str(&s).ok()
}

/// The wall-clock part of a time stamp with a zone (Excel has no time zones).
fn strip_zone(s: &str) -> String {
    let s = s.trim();
    if let Some(t) = s.strip_suffix('Z') {
        return t.to_owned();
    }
    // Zone after the time: the last '+' or '-' past the date.
    match s.rfind(['+', '-']) {
        Some(i) if i > 10 => s[..i].trim_end().to_owned(),
        _ => s.to_owned(),
    }
}

fn column_width(c: &XColumn) -> f64 {
    let header = c
        .name
        .chars()
        .map(|ch| if ch.is_ascii() { 1.0 } else { 2.0 })
        .sum::<f64>()
        + 2.0;
    let data: f64 = match c.xtype {
        XType::Bool => 6.0,
        XType::Int => 10.0,
        XType::BigInt => 20.0,
        XType::Decimal | XType::Float => 14.0,
        XType::Date => 11.0,
        XType::Time => 9.0,
        XType::DateTime | XType::DateTimeTz => 19.0,
        _ => 24.0,
    };
    header.max(data).min(60.0)
}

/// A valid, at most 31-character sheet name.
pub fn sheet_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if matches!(c, '[' | ']' | ':' | '*' | '?' | '/' | '\\') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('\'').trim();
    let cleaned = if cleaned.is_empty() || cleaned.eq_ignore_ascii_case("history") {
        "Sheet"
    } else {
        cleaned
    };
    cleaned.chars().take(31).collect()
}

fn suffixed(base: &str, n: usize) -> String {
    let suffix = format!(" ({n})");
    let keep = 31 - suffix.chars().count();
    format!("{}{suffix}", base.chars().take(keep).collect::<String>())
}

fn unique_name(taken: &[String], name: &str) -> String {
    let mut candidate = name.to_owned();
    let mut n = 2;
    while taken.iter().any(|t| t.eq_ignore_ascii_case(&candidate)) {
        candidate = suffixed(name, n);
        n += 1;
    }
    candidate
}

// ---------------------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------------------

/// One cell read from a workbook.
#[derive(Debug, Clone, PartialEq)]
pub enum XlCell {
    Empty,
    Text(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    /// ISO date / date-time (`2024-01-02`, `2024-01-02 03:04:05`).
    Date(String),
    DateTime(String),
    Time(String),
}

impl XlCell {
    /// The cell as the text an import works with.
    pub fn text(&self) -> Option<String> {
        Some(match self {
            XlCell::Empty => return None,
            XlCell::Text(s) | XlCell::Date(s) | XlCell::DateTime(s) | XlCell::Time(s) => s.clone(),
            XlCell::Int(i) => i.to_string(),
            XlCell::Float(f) => {
                // Whole numbers stored as floats (Excel has nothing else) read as integers.
                if f.fract() == 0.0 && f.abs() < 1e15 {
                    format!("{}", *f as i64)
                } else {
                    super::value::float_text(*f)
                }
            }
            XlCell::Bool(b) => if *b { "true" } else { "false" }.into(),
        })
    }
}

fn read_err(e: impl std::fmt::Display) -> DbError {
    DbError::query(tr!(TRANSFER_COULDNT_READ_EXCEL_FILE_E, e))
}

/// Sheet names of a workbook (.xlsx / .xls / .ods).
pub fn sheet_names(path: &Path) -> DbResult<Vec<String>> {
    use calamine::Reader;
    let wb = calamine::open_workbook_auto(path).map_err(read_err)?;
    Ok(wb.sheet_names())
}

/// Reads the rows of `sheet` in order, calling `f` with each row (missing cells are
/// `Empty`). `f` returns `false` to stop. .xlsx is read cell by cell; other formats are
/// loaded whole first.
pub fn read_rows(path: &Path, sheet: &str, mut f: impl FnMut(Vec<XlCell>) -> bool) -> DbResult<()> {
    let is_xlsx = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("xlsx") || e.eq_ignore_ascii_case("xlsm"));
    if is_xlsx {
        let file = std::io::BufReader::new(std::fs::File::open(path)?);
        return read_xlsx(file, sheet, f);
    }
    use calamine::Reader;
    let mut wb = calamine::open_workbook_auto(path).map_err(read_err)?;
    let range = wb.worksheet_range(sheet).map_err(read_err)?;
    for row in range.rows() {
        let cells = row.iter().map(from_data).collect();
        if !f(cells) {
            break;
        }
    }
    Ok(())
}

fn read_xlsx<RS: Read + Seek>(
    rs: RS,
    sheet: &str,
    mut f: impl FnMut(Vec<XlCell>) -> bool,
) -> DbResult<()> {
    use calamine::Reader;
    let mut wb: calamine::Xlsx<RS> = calamine::Xlsx::new(rs).map_err(read_err)?;
    let mut reader = wb.worksheet_cells_reader(sheet).map_err(read_err)?;
    let start_row = reader.dimensions().start.0;
    let mut row: Vec<XlCell> = Vec::new();
    let mut row_index = start_row;
    while let Some(cell) = reader.next_cell().map_err(read_err)? {
        let (r, c) = cell.get_position();
        while r > row_index {
            if !f(std::mem::take(&mut row)) {
                return Ok(());
            }
            row_index += 1;
        }
        let c = c as usize;
        if row.len() <= c {
            row.resize(c + 1, XlCell::Empty);
        }
        row[c] = from_data_ref(cell.get_value());
    }
    if !row.is_empty() {
        f(row);
    }
    Ok(())
}

fn from_data_ref(v: &calamine::DataRef<'_>) -> XlCell {
    use calamine::DataRef as D;
    match v {
        D::Empty | D::Error(_) => XlCell::Empty,
        D::String(s) => XlCell::Text(s.clone()),
        D::SharedString(s) => XlCell::Text((*s).to_owned()),
        D::Int(i) => XlCell::Int(*i),
        D::Float(f) => XlCell::Float(*f),
        D::Bool(b) => XlCell::Bool(*b),
        D::DateTime(d) => excel_date_cell(d),
        D::DateTimeIso(s) => XlCell::DateTime(s.replacen('T', " ", 1)),
        D::DurationIso(s) => XlCell::Text(s.clone()),
    }
}

fn from_data(v: &calamine::Data) -> XlCell {
    use calamine::Data as D;
    match v {
        D::Empty | D::Error(_) => XlCell::Empty,
        D::String(s) => XlCell::Text(s.clone()),
        D::Int(i) => XlCell::Int(*i),
        D::Float(f) => XlCell::Float(*f),
        D::Bool(b) => XlCell::Bool(*b),
        D::DateTime(d) => excel_date_cell(d),
        D::DateTimeIso(s) => XlCell::DateTime(s.replacen('T', " ", 1)),
        D::DurationIso(s) => XlCell::Text(s.clone()),
    }
}

fn excel_date_cell(d: &calamine::ExcelDateTime) -> XlCell {
    if d.is_duration() {
        return XlCell::Float(d.as_f64());
    }
    let v = d.as_f64();
    let (y, mo, da, h, mi, s, ms) = d.to_ymd_hms_milli();
    if v < 1.0 {
        // Time of day only.
        return XlCell::Time(format!("{h:02}:{mi:02}:{s:02}"));
    }
    if v.fract() == 0.0 {
        return XlCell::Date(format!("{y:04}-{mo:02}-{da:02}"));
    }
    if ms > 0 {
        XlCell::DateTime(format!(
            "{y:04}-{mo:02}-{da:02} {h:02}:{mi:02}:{s:02}.{ms:03}"
        ))
    } else {
        XlCell::DateTime(format!("{y:04}-{mo:02}-{da:02} {h:02}:{mi:02}:{s:02}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::value::XType;

    fn col(name: &str, xtype: XType) -> XColumn {
        XColumn {
            name: name.into(),
            type_name: String::new(),
            xtype,
        }
    }

    fn read_all(path: &Path, sheet: &str) -> Vec<Vec<XlCell>> {
        let mut out = Vec::new();
        read_rows(path, sheet, |r| {
            out.push(r);
            true
        })
        .unwrap();
        out
    }

    #[test]
    fn big_numbers_stay_exact_as_text() {
        let dir = std::env::temp_dir().join(format!("dbclient-xlsx-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.xlsx");
        let mut w = XlsxWriter::new(&path).unwrap();
        w.start_table(
            "订单",
            &[
                col("id", XType::BigInt),
                col("amount", XType::Decimal),
                col("name", XType::Text),
                col("at", XType::DateTime),
            ],
        )
        .unwrap();
        w.write_row(&[
            XValue::Int(i64::MAX),
            XValue::Decimal("12345678901234567890.123456789".into()),
            XValue::Text("中文 😀".into()),
            XValue::DateTime("2024-01-02 03:04:05".into()),
        ])
        .unwrap();
        w.write_row(&[
            XValue::Int(123_456_789_012_345),
            XValue::Decimal("19.99".into()),
            XValue::Null,
            XValue::DateTimeTz("2024-01-02 03:04:05.5+08".into()),
        ])
        .unwrap();
        w.write_row(&[
            XValue::Int(1_234_567_890_123_456),
            XValue::Decimal("0.1".into()),
            XValue::Text(String::new()),
            XValue::Date("2024-02-29".into()),
        ])
        .unwrap();
        assert_eq!(w.big_numbers_as_text, 3);
        let sheets = w.finish().unwrap();
        assert_eq!(sheets, vec!["订单"]);

        let rows = read_all(&path, "订单");
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0][0], XlCell::Text("id".into()));
        // More than 15 digits: text, every digit kept.
        assert_eq!(rows[1][0], XlCell::Text("9223372036854775807".into()));
        assert_eq!(
            rows[1][1],
            XlCell::Text("12345678901234567890.123456789".into())
        );
        assert_eq!(rows[1][2], XlCell::Text("中文 😀".into()));
        assert_eq!(rows[1][3], XlCell::DateTime("2024-01-02 03:04:05".into()));
        // 15 digits fit: a number.
        assert_eq!(rows[2][0].text().unwrap(), "123456789012345");
        assert!(matches!(rows[2][0], XlCell::Float(_) | XlCell::Int(_)));
        assert_eq!(rows[2][1], XlCell::Float(19.99));
        assert_eq!(rows[2][2], XlCell::Empty);
        assert_eq!(
            rows[2][3],
            XlCell::DateTime("2024-01-02 03:04:05.500".into())
        );
        assert_eq!(rows[3][0], XlCell::Text("1234567890123456".into()));
        assert_eq!(rows[3][3], XlCell::Date("2024-02-29".into()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn long_results_continue_on_more_sheets() {
        let dir = std::env::temp_dir().join(format!("dbclient-xlsx-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.xlsx");
        let mut w = XlsxWriter::new(&path).unwrap().with_rows_per_sheet(3);
        w.start_table("t", &[col("n", XType::Int)]).unwrap();
        for i in 0..5 {
            w.write_row(&[XValue::Int(i)]).unwrap();
        }
        let sheets = w.finish().unwrap();
        assert_eq!(sheets, vec!["t", "t (2)", "t (3)"]);
        assert_eq!(sheet_names(&path).unwrap(), sheets);
        let rows = read_all(&path, "t (3)");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0], XlCell::Text("n".into()));
        assert_eq!(rows[1][0].text().unwrap(), "4");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sheet_names_are_valid() {
        assert_eq!(sheet_name("a/b:c"), "a_b_c");
        assert_eq!(sheet_name(&"x".repeat(40)).len(), 31);
        assert_eq!(suffixed(&"x".repeat(31), 2).chars().count(), 31);
        assert_eq!(sheet_name(""), "Sheet");
        assert_eq!(strip_zone("2024-01-02 03:04:05+08"), "2024-01-02 03:04:05");
        assert_eq!(
            strip_zone("2024-01-02 03:04:05-05:30"),
            "2024-01-02 03:04:05"
        );
        assert_eq!(strip_zone("2024-01-02"), "2024-01-02");
    }
}
