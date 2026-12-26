//! Notes as Markdown: one file per database, in a fixed order (terms by name, examples by
//! title, tables by schema and name, columns by name), without times or ids, so the file can
//! sit in a project's git and diffs show only what changed. [`parse`] reads it back; a
//! round trip gives the same notes.
//!
//! ~~~text
//! # 库的说明 · shop
//!
//! ## 术语
//! ### 活跃用户
//! 30 天内有订单的用户
//! - 相关的表：`orders`、`users`
//! ```sql
//! …
//! ```
//!
//! ## 示例查询
//! ### 每天的订单数
//! 说明
//! ```sql
//! …
//! ```
//!
//! ## 表 `public`.`orders`
//! 订单表……
//! ### 列 `status`
//! - 含义：订单状态
//! - 单位：分
//! - 值 `1`：待支付
//! - 备注：第一行
//!   第二行
//! ~~~
//!
//! Headings and labels follow the UI language (the English file says `## Table`,
//! `- Meaning: ` and so on); [`parse`] reads both languages, also mixed in one file, so
//! files exported before 1.10.0 (always Chinese) still import.
//!
//! Free text (a table's text, a definition, a note) is written as it is; a line that would
//! read as structure (a heading, a fence, a `\`, the related-tables line) gets a `\` in front,
//! taken off again when reading.

use super::model::{ColumnNote, DbNotes, Example, TableNote, TargetKind, Term, ValueNote};
use crate::error::{DbError, DbResult};
use crate::i18n::{msg, Msg};

/// Both spellings of a structural word: what [`parse`] accepts.
fn both(m: &Msg) -> [&'static str; 2] {
    [m.zh, m.en]
}

/// `line` without one of `m`'s spellings in front.
fn strip<'a>(line: &'a str, m: &Msg) -> Option<&'a str> {
    both(m).into_iter().find_map(|p| line.strip_prefix(p))
}

fn is_related(line: &str) -> bool {
    strip(line, &msg::NOTES_MD_RELATED).is_some()
}

fn needs_escape(line: &str) -> bool {
    line.starts_with('#')
        || line.starts_with("```")
        || line.starts_with("~~~")
        || line.starts_with('\\')
        || is_related(line)
}

fn free_text(out: &mut String, text: &str) {
    for line in text.lines() {
        if needs_escape(line) {
            out.push('\\');
        }
        out.push_str(line);
        out.push('\n');
    }
}

fn unescape(line: &str) -> &str {
    line.strip_prefix('\\').unwrap_or(line)
}

/// A code span that holds `s` whatever backticks it has.
fn code(s: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for ch in s.chars() {
        if ch == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat(longest + 1);
    if s.starts_with('`')
        || s.ends_with('`')
        || s.is_empty()
        || (s.starts_with(' ') && s.ends_with(' '))
    {
        format!("{fence} {s} {fence}")
    } else {
        format!("{fence}{s}{fence}")
    }
}

/// Reads one code span at the start of `s`; returns its content and the rest.
fn read_code(s: &str) -> Option<(String, &str)> {
    let n = s.chars().take_while(|c| *c == '`').count();
    if n == 0 {
        return None;
    }
    let body = &s[n..];
    let fence = "`".repeat(n);
    let mut from = 0;
    while let Some(i) = body[from..].find(&fence) {
        let at = from + i;
        let after = &body[at + n..];
        // The closing run must be exactly n backticks long.
        if after.starts_with('`') {
            from = at + n + after.chars().take_while(|c| *c == '`').count();
            continue;
        }
        let mut content = &body[..at];
        // The writer pads a value that starts and ends with a space (or is empty, or all
        // spaces) with one space on each side: take exactly those off.
        if content.len() >= 2 && content.starts_with(' ') && content.ends_with(' ') {
            content = &content[1..content.len() - 1];
        }
        return Some((content.to_owned(), after));
    }
    None
}

fn fenced(out: &mut String, lang: &str, body: &str) {
    let mut longest = 2;
    for line in body.lines() {
        let n = line.chars().take_while(|c| *c == '`').count();
        longest = longest.max(n);
    }
    let fence = "`".repeat(longest + 1);
    out.push_str(&format!("{fence}{lang}\n{body}\n{fence}\n"));
}

fn table_heading(t: &TableNote) -> String {
    let word = match t.kind {
        TargetKind::Table => trs!(NOTES_MD_TABLE),
        TargetKind::Collection => trs!(NOTES_MD_COLLECTION),
        TargetKind::KeyPattern => "key",
    };
    match &t.schema {
        Some(s) => format!("## {word} {}.{}", code(s), code(&t.name)),
        None => format!("## {word} {}", code(&t.name)),
    }
}

/// The Markdown of one database's notes.
pub fn render(database: &str, notes: &DbNotes) -> String {
    let mut out = tr!(NOTES_MD_TITLE, database) + "\n\n";
    out.push_str(trs!(NOTES_MD_INTRO));
    out.push('\n');
    if !notes.terms.is_empty() {
        out.push_str(&format!("\n## {}\n", trs!(NOTES_MD_TERMS)));
        for t in &notes.terms {
            out.push_str(&format!("\n### {}\n\n", t.name));
            if !t.definition.is_empty() {
                free_text(&mut out, &t.definition);
            }
            if !t.tables.is_empty() {
                out.push('\n');
                out.push_str(trs!(NOTES_MD_RELATED));
                out.push_str(
                    &t.tables
                        .iter()
                        .map(|x| code(x))
                        .collect::<Vec<_>>()
                        .join(trs!(NOTES_MD_RELATED_SEP)),
                );
                out.push('\n');
            }
            if !t.sql.is_empty() {
                out.push('\n');
                fenced(&mut out, "sql", &t.sql);
            }
        }
    }
    if !notes.examples.is_empty() {
        out.push_str(&format!("\n## {}\n", trs!(NOTES_MD_EXAMPLES)));
        for e in &notes.examples {
            out.push_str(&format!("\n### {}\n\n", e.title));
            if !e.note.is_empty() {
                free_text(&mut out, &e.note);
                out.push('\n');
            }
            fenced(&mut out, "sql", &e.sql);
        }
    }
    for t in &notes.tables {
        out.push('\n');
        out.push_str(&table_heading(t));
        out.push('\n');
        if !t.text.is_empty() {
            out.push('\n');
            free_text(&mut out, &t.text);
        }
        for c in &t.columns {
            let word = if t.kind == TargetKind::Collection {
                trs!(NOTES_MD_FIELD)
            } else {
                trs!(NOTES_MD_COLUMN)
            };
            out.push_str(&format!("\n### {word} {}\n\n", code(&c.name)));
            if !c.meaning.is_empty() {
                out.push_str(&format!("{}{}\n", trs!(NOTES_MD_MEANING), c.meaning));
            }
            if !c.unit.is_empty() {
                out.push_str(&format!("{}{}\n", trs!(NOTES_MD_UNIT), c.unit));
            }
            for v in &c.values {
                out.push_str(&format!(
                    "{}{}{}{}\n",
                    trs!(NOTES_MD_VALUE),
                    code(&v.value),
                    trs!(NOTES_MD_VALUE_SEP),
                    v.label
                ));
            }
            if !c.remark.is_empty() {
                let mut lines = c.remark.lines();
                out.push_str(trs!(NOTES_MD_REMARK));
                out.push_str(lines.next().unwrap_or_default());
                out.push('\n');
                for l in lines {
                    out.push_str("  ");
                    out.push_str(l);
                    out.push('\n');
                }
            }
        }
    }
    out
}

/// A file name for a database's Markdown (`<db>.notes.md`, unsafe characters replaced).
pub fn file_name(database: &str) -> String {
    let safe: String = database
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!(
        "{}.notes.md",
        if safe.is_empty() { "db".into() } else { safe }
    )
}

#[derive(PartialEq)]
enum Section {
    None,
    Terms,
    Examples,
    Table,
}

fn bad(line_no: usize, what: &str) -> DbError {
    DbError::config(tr!(NOTES_LINE_LINE_NO_WHAT, line_no, what))
        .with_hint(trs!(NOTES_FILE_SHOULD_DATABASE_NOTES_EXPORTED))
}

/// Splits `a`.`b` / `a` into names.
fn read_names(mut s: &str, line_no: usize) -> DbResult<Vec<String>> {
    let mut names = Vec::new();
    loop {
        let (n, rest) = read_code(s.trim_start())
            .ok_or_else(|| bad(line_no, trs!(NOTES_NAMES_GO_BACKTICKS)))?;
        names.push(n);
        let rest = rest.trim_start();
        if let Some(r) = rest.strip_prefix('.') {
            s = r;
        } else if rest.is_empty() {
            return Ok(names);
        } else {
            return Err(bad(line_no, trs!(NOTES_EXTRA_TEXT_AFTER_NAME)));
        }
    }
}

/// Reads a fenced block starting at `lines[i]` (the opening fence); returns its body and the
/// index after the closing fence.
fn read_fence(lines: &[&str], i: usize) -> DbResult<(String, usize)> {
    let open = lines[i];
    let n = open.chars().take_while(|c| *c == '`').count();
    let mut body = Vec::new();
    let mut j = i + 1;
    while j < lines.len() {
        let l = lines[j];
        let m = l.chars().take_while(|c| *c == '`').count();
        if m >= n && l[m..].trim().is_empty() {
            return Ok((body.join("\n"), j + 1));
        }
        body.push(l);
        j += 1;
    }
    Err(bad(i + 1, trs!(NOTES_CODE_BLOCK_ISNT_CLOSED)))
}

/// Collects free-text lines until a heading or a fence (or the related-tables line).
fn read_text(lines: &[&str], mut i: usize) -> (String, usize) {
    let mut text = Vec::new();
    while i < lines.len() {
        let l = lines[i];
        if l.starts_with('#') || l.starts_with("```") || is_related(l) || l.starts_with("~~~") {
            break;
        }
        text.push(unescape(l));
        i += 1;
    }
    (text.join("\n").trim().to_owned(), i)
}

/// Reads notes back from [`render`]'s Markdown.
pub fn parse(src: &str) -> DbResult<DbNotes> {
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let lines: Vec<&str> = src.lines().collect();
    let mut notes = DbNotes::default();
    let mut section = Section::None;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim_end();
        let no = i + 1;
        if line.starts_with("# ") || line.trim().is_empty() || line.starts_with("<!--") {
            i += 1;
            continue;
        }
        if let Some(h) = line.strip_prefix("## ") {
            let h = h.trim();
            i += 1;
            if both(&msg::NOTES_MD_TERMS).contains(&h) {
                section = Section::Terms;
                continue;
            }
            if both(&msg::NOTES_MD_EXAMPLES).contains(&h) {
                section = Section::Examples;
                continue;
            }
            let word = |m: &Msg| strip(h, m).and_then(|r| r.strip_prefix(' '));
            let (kind, rest) = if let Some(r) = word(&msg::NOTES_MD_TABLE) {
                (TargetKind::Table, r)
            } else if let Some(r) = word(&msg::NOTES_MD_COLLECTION) {
                (TargetKind::Collection, r)
            } else if let Some(r) = h.strip_prefix("key ") {
                (TargetKind::KeyPattern, r)
            } else {
                return Err(bad(no, &tr!(NOTES_UNKNOWN_HEADING_H, h)));
            };
            let names = read_names(rest, no)?;
            let (schema, name) = match names.as_slice() {
                [n] => (None, n.clone()),
                [s, n] => (Some(s.clone()), n.clone()),
                _ => return Err(bad(no, trs!(NOTES_TABLE_NAME_HAS_MOST_TWO))),
            };
            let (text, next) = read_text(&lines, i);
            i = next;
            notes.tables.push(TableNote {
                schema,
                name,
                kind,
                text,
                ..Default::default()
            });
            section = Section::Table;
            continue;
        }
        if let Some(h) = line.strip_prefix("### ") {
            let h = h.trim();
            i += 1;
            match section {
                Section::Terms => {
                    let (definition, mut j) = read_text(&lines, i);
                    let mut term = Term {
                        name: h.to_owned(),
                        definition,
                        ..Default::default()
                    };
                    loop {
                        while j < lines.len() && lines[j].trim().is_empty() {
                            j += 1;
                        }
                        if j >= lines.len() {
                            break;
                        }
                        if let Some(r) = strip(lines[j], &msg::NOTES_MD_RELATED) {
                            for part in split_related(r.trim_end(), j + 1)? {
                                term.tables.push(part);
                            }
                            j += 1;
                        } else if lines[j].starts_with("```") {
                            let (body, next) = read_fence(&lines, j)?;
                            term.sql = body;
                            j = next;
                        } else {
                            break;
                        }
                    }
                    notes.terms.push(term);
                    i = j;
                }
                Section::Examples => {
                    let (note, mut j) = read_text(&lines, i);
                    while j < lines.len() && lines[j].trim().is_empty() {
                        j += 1;
                    }
                    if j >= lines.len() || !lines[j].starts_with("```") {
                        return Err(bad(no, trs!(NOTES_EXAMPLE_QUERY_NEEDS_SQL_CODE)));
                    }
                    let (sql, next) = read_fence(&lines, j)?;
                    notes.examples.push(Example {
                        title: h.to_owned(),
                        sql,
                        note,
                        ..Default::default()
                    });
                    i = next;
                }
                Section::Table => {
                    let word = |m: &Msg| strip(h, m).and_then(|r| r.strip_prefix(' '));
                    let rest = word(&msg::NOTES_MD_COLUMN)
                        .or_else(|| word(&msg::NOTES_MD_FIELD))
                        .ok_or_else(|| {
                            bad(no, trs!(NOTES_SUBHEADINGS_UNDER_TABLE_SHOULD_COLUMN))
                        })?;
                    let names = read_names(rest, no)?;
                    let [name] = names.as_slice() else {
                        return Err(bad(no, trs!(NOTES_COLUMN_NAME_HAS_ONLY_ONE)));
                    };
                    let (col, next) = read_column(&lines, i, name)?;
                    notes.tables.last_mut().expect("section").columns.push(col);
                    i = next;
                }
                Section::None => {
                    return Err(bad(no, trs!(NOTES_SUBHEADING_NEEDS_TERMS_EXAMPLE_QUERIES)))
                }
            }
            continue;
        }
        return Err(bad(no, &tr!(NOTES_UNKNOWN_LINE, line = short(line))));
    }
    notes.normalize()?;
    Ok(notes)
}

fn short(s: &str) -> String {
    let t: String = s.chars().take(40).collect();
    if t.len() < s.len() {
        format!("{t}…")
    } else {
        t
    }
}

fn split_related(mut s: &str, line_no: usize) -> DbResult<Vec<String>> {
    let mut out = Vec::new();
    loop {
        let (n, rest) = read_code(s.trim_start())
            .ok_or_else(|| bad(line_no, trs!(NOTES_RELATED_TABLES_GO_BACKTICKS_SEPARATED)))?;
        out.push(n);
        let rest = rest.trim_start();
        if rest.is_empty() {
            return Ok(out);
        }
        // `、` (Chinese files) or `,` (English files).
        s = rest
            .strip_prefix('、')
            .or_else(|| rest.strip_prefix(','))
            .ok_or_else(|| bad(line_no, trs!(NOTES_SEPARATE_RELATED_TABLES_COMMAS)))?;
    }
}

fn read_column(lines: &[&str], mut i: usize, name: &str) -> DbResult<(ColumnNote, usize)> {
    let mut c = ColumnNote {
        name: name.to_owned(),
        ..Default::default()
    };
    while i < lines.len() {
        let l = lines[i].trim_end();
        let no = i + 1;
        if l.is_empty() {
            i += 1;
            continue;
        }
        if l.starts_with('#') {
            break;
        }
        if let Some(r) = strip(l, &msg::NOTES_MD_MEANING) {
            c.meaning = r.to_owned();
        } else if let Some(r) = strip(l, &msg::NOTES_MD_UNIT) {
            c.unit = r.to_owned();
        } else if let Some(r) = strip(l, &msg::NOTES_MD_VALUE) {
            let (value, rest) =
                read_code(r).ok_or_else(|| bad(no, trs!(NOTES_VALUES_GO_BACKTICKS_VALUE_1_PENDING)))?;
            // Full-width `：` (Chinese files) or `:`.
            let label = rest
                .strip_prefix('：')
                .or_else(|| rest.strip_prefix(':'))
                .ok_or_else(|| bad(no, trs!(NOTES_VALUE_NEEDS_MEANING_AFTER)))?;
            c.values.push(ValueNote {
                value,
                label: label.trim().to_owned(),
            });
        } else if let Some(r) = strip(l, &msg::NOTES_MD_REMARK) {
            let mut text = vec![r.to_owned()];
            let mut j = i + 1;
            loop {
                // Indented lines continue the remark; blank lines only when more follow.
                let mut k = j;
                while k < lines.len() && lines[k].trim().is_empty() {
                    k += 1;
                }
                if k < lines.len() && lines[k].starts_with("  ") {
                    for _ in j..k {
                        text.push(String::new());
                    }
                    text.push(lines[k][2..].to_owned());
                    j = k + 1;
                } else {
                    break;
                }
            }
            c.remark = text.join("\n");
            i = j;
            continue;
        } else {
            return Err(bad(
                no,
                &tr!(NOTES_UNKNOWN_LINE_UNDER_COLUMN_LINE, line = short(l)),
            ));
        }
        i += 1;
    }
    Ok((c, i))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Files exported under the app's old name (up to 1.15.0), in either language.
    #[test]
    fn files_exported_under_the_old_name() {
        use crate::i18n::{with_lang, Lang};
        for lang in [Lang::Zh, Lang::En] {
            let now = with_lang(lang, || render("shop", &rich()));
            assert!(now.contains("DBCubby"));
            let old = now.replace("DBCubby", "DB Client");
            assert_eq!(render("shop", &parse(&old).unwrap()), render("shop", &parse(&now).unwrap()));
        }
    }

    fn rich() -> DbNotes {
        let mut n = DbNotes::default();
        let t = n.table_mut(Some("public"), "orders", TargetKind::Table);
        t.text = "订单主表，一行一个订单。\n\n# 不是标题\n```不是代码\n\\反斜杠开头\n- 相关的表：不是术语\n- Related tables: not a term either".into();
        t.columns.push(ColumnNote {
            name: "status".into(),
            meaning: "订单状态".into(),
            unit: String::new(),
            values: vec![
                ValueNote {
                    value: "1".into(),
                    label: "待支付".into(),
                },
                ValueNote {
                    value: "2".into(),
                    label: "已支付".into(),
                },
                ValueNote {
                    value: "a`b".into(),
                    label: "带反引号的值".into(),
                },
                ValueNote {
                    value: "".into(),
                    label: "空字符串".into(),
                },
                ValueNote {
                    value: " x ".into(),
                    label: "两边有空格".into(),
                },
            ],
            remark: "第一行\n\n第三行（中间空一行）\n  缩进的行".into(),
            updated_at: 0,
        });
        t.columns.push(ColumnNote {
            name: "amount".into(),
            meaning: "金额".into(),
            unit: "分".into(),
            ..Default::default()
        });
        let u = n.table_mut(None, "weird.name`x", TargetKind::Table);
        u.columns.push(ColumnNote {
            name: "col with space".into(),
            remark: "r".into(),
            ..Default::default()
        });
        let k = n.table_mut(None, "user:*:profile", TargetKind::KeyPattern);
        k.text = "用户资料，hash".into();
        let c = n.table_mut(None, "events", TargetKind::Collection);
        c.columns.push(ColumnNote {
            name: "payload.kind".into(),
            meaning: "事件类型".into(),
            ..Default::default()
        });
        n.terms.push(Term {
            name: "活跃用户".into(),
            definition: "30 天内有订单的用户".into(),
            sql: "SELECT user_id FROM orders\nWHERE created_at > now() - interval '30 days'\n-- ``` 三个反引号".into(),
            tables: vec!["public.orders".into(), "public.users".into()],
            ..Default::default()
        });
        n.terms.push(Term {
            name: "GMV".into(),
            definition: "成交总额，含退款".into(),
            ..Default::default()
        });
        n.examples.push(Example {
            title: "每天的订单数".into(),
            sql: "SELECT date(created_at), count(*) FROM orders GROUP BY 1".into(),
            note: "按下单日期分组".into(),
            ..Default::default()
        });
        n.normalize().unwrap();
        n
    }

    fn strip(mut n: DbNotes) -> DbNotes {
        for t in &mut n.terms {
            t.id.clear();
        }
        for e in &mut n.examples {
            e.id.clear();
        }
        n
    }

    #[test]
    fn round_trip_keeps_everything() {
        let n = rich();
        let md = render("shop", &n);
        let back = parse(&md).unwrap();
        assert_eq!(strip(back.clone()), strip(n.clone()), "\n{md}");
        // Rendering again gives the very same file.
        assert_eq!(render("shop", &back), md);
    }

    #[test]
    fn order_is_fixed() {
        let mut a = rich();
        let md1 = render("shop", &a);
        a.tables.reverse();
        a.terms.reverse();
        a.normalize().unwrap();
        assert_eq!(render("shop", &a), md1);
        assert!(md1.find("## 术语").unwrap() < md1.find("## 示例查询").unwrap());
        assert!(md1.find("`events`").unwrap() < md1.find("`public`.`orders`").unwrap());
    }

    #[test]
    fn hand_written_file_reads() {
        let md = "# 库的说明 · x\n\n## 表 `users`\n\n用户表\n\n### 列 `kind`\n- 含义：类型\n- 值 `1`: 普通\n- 值 `2`：会员\n";
        let n = parse(md).unwrap();
        let c = n.table(None, "users").unwrap().column("kind").unwrap();
        assert_eq!(c.values.len(), 2);
        assert_eq!(c.label_of("1"), Some("普通"));
    }

    #[test]
    fn errors_point_at_the_line() {
        let e = parse("## 表 `t`\n### 列 `c`\n- 胡说\n").unwrap_err();
        assert!(e.message.starts_with("第 3 行"), "{}", e.message);
        assert!(parse("## 不知道\n").is_err());
        assert!(parse("## 示例查询\n### x\n没有代码块\n").is_err());
    }

    fn in_lang<T>(lang: crate::i18n::Lang, f: impl FnOnce() -> T) -> T {
        crate::i18n::with_lang(lang, f)
    }

    #[test]
    fn english_export_round_trips() {
        use crate::i18n::Lang;
        let n = rich();
        let md = in_lang(Lang::En, || render("shop", &n));
        for want in [
            "# Database notes · shop\n",
            "\n## Terms\n",
            "\n## Example queries\n",
            "\n## Table `public`.`orders`\n",
            "\n### Column `status`\n",
            "- Meaning: ",
            "- Value `1`: ",
            "- Remark: ",
            "- Related tables: `public.orders`, `public.users`\n",
            "\\- Related tables: not a term either\n",
        ] {
            assert!(md.contains(want), "missing {want:?}\n{md}");
        }
        for zh in [
            "## 术语",
            "## 示例查询",
            "## 表 ",
            "### 列 ",
            "- 含义：",
            "- 值 ",
            "- 备注：",
        ] {
            assert!(!md.contains(zh), "{zh:?} in the English file\n{md}");
        }
        // Reads back the same in either UI language, and renders to the same file again.
        for lang in [Lang::En, Lang::Zh] {
            let back = in_lang(lang, || parse(&md)).unwrap();
            assert_eq!(strip(back.clone()), strip(n.clone()), "\n{md}");
            assert_eq!(in_lang(Lang::En, || render("shop", &back)), md);
        }
    }

    #[test]
    fn chinese_export_still_imports_in_english() {
        use crate::i18n::Lang;
        let n = rich();
        // What 1.9.0 and earlier wrote (always Chinese).
        let md = in_lang(Lang::Zh, || render("shop", &n));
        assert!(md.starts_with("# 库的说明 · shop\n"), "{md}");
        assert!(md.contains("\n## 表 `public`.`orders`\n"), "{md}");
        let back = in_lang(Lang::En, || parse(&md)).unwrap();
        assert_eq!(strip(back), strip(n));
        // A hand-written 1.9.0 file, read with the English UI.
        let old = "# 库的说明 · x\n\n## 术语\n\n### 活跃用户\n\n30 天内有订单\n\n- 相关的表：`orders`、`users`\n\n## 表 `users`\n\n用户表\n\n### 列 `kind`\n- 含义：类型\n- 单位：个\n- 值 `1`：普通\n- 备注：第一行\n  第二行\n\n## 集合 `events`\n\n### 字段 `type`\n- 含义：事件类型\n";
        let n = in_lang(Lang::En, || parse(old)).unwrap();
        assert_eq!(n.terms[0].tables, ["orders", "users"]);
        let c = n.table(None, "users").unwrap().column("kind").unwrap();
        assert_eq!((c.meaning.as_str(), c.unit.as_str()), ("类型", "个"));
        assert_eq!(c.label_of("1"), Some("普通"));
        assert_eq!(c.remark, "第一行\n第二行");
        let e = n.table(None, "events").unwrap();
        assert_eq!(e.kind, TargetKind::Collection);
        assert_eq!(e.column("type").unwrap().meaning, "事件类型");
    }

    #[test]
    fn mixed_headings_read() {
        let md = "# Database notes · x\n\n## Terms\n\n### GMV\n\nGross value\n\n- 相关的表：`orders`, `refunds`\n\n## 示例查询\n\n### Daily\n\n```sql\nSELECT 1\n```\n\n## Table `users`\n\n### 列 `kind`\n- Meaning: type\n- 单位：个\n- Value `1`:plain\n- 值 `2`：会员\n- Remark: one\n  two\n\n## Collection `events`\n\n### Field `type`\n- Meaning: event type\n";
        let n = parse(md).unwrap();
        assert_eq!(n.terms[0].tables, ["orders", "refunds"]);
        assert_eq!(n.examples[0].sql, "SELECT 1");
        let c = n.table(None, "users").unwrap().column("kind").unwrap();
        assert_eq!((c.meaning.as_str(), c.unit.as_str()), ("type", "个"));
        assert_eq!(
            (c.label_of("1"), c.label_of("2")),
            (Some("plain"), Some("会员"))
        );
        assert_eq!(c.remark, "one\ntwo");
        assert_eq!(
            n.table(None, "events")
                .unwrap()
                .column("type")
                .unwrap()
                .meaning,
            "event type"
        );
        // Errors follow the UI language.
        let e = crate::i18n::with_lang(crate::i18n::Lang::En, || {
            parse("## Table `t`\n### Column `c`\n- nonsense\n")
        })
        .unwrap_err();
        assert!(e.message.starts_with("Line 3: "), "{}", e.message);
    }

    #[test]
    fn code_spans() {
        for s in ["a", "a`b", "`a", "a``b`", "", " x ", "public.orders"] {
            let c = code(s);
            let (back, rest) = read_code(&c).unwrap();
            assert_eq!(back, s, "{c}");
            assert!(rest.is_empty());
        }
        assert_eq!(file_name("shop/db 1"), "shop_db_1.notes.md");
    }
}
