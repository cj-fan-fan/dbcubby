//! Output files of a task: the file name template, and which old files the retention policy
//! removes.
//!
//! Template: literal text with `{conn}`, `{db}`, `{task}`, `{coll}` (MongoDB: one file per
//! collection) and date-time fields made of `yyyy` `yy` `MM` `dd` `HH` `mm` `ss` and
//! separators, e.g. `{conn}_{db}_{yyyyMMdd_HHmm}.sql.gz`. Old files are only ever chosen from
//! the files this task recorded writing, and only while their name still fits the template:
//! nothing else in the folder is touched.

use serde::{Deserialize, Serialize};

use super::time::LocalParts;
use crate::platform::names::{self, Distinct};

/// Values of the name fields for one task.
#[derive(Debug, Clone, Default)]
pub struct Vars {
    pub conn: String,
    pub db: String,
    pub task: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Seg {
    Lit(String),
    Conn,
    Db,
    Task,
    Coll,
    /// Date-time pattern (letters and separators).
    Date(String),
}

fn parse(template: &str) -> Result<Vec<Seg>, String> {
    let mut segs = Vec::new();
    let mut lit = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        lit.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('}') else {
            return Err(trs!(SCHEDULE_OPEN_BRACE_UNMATCHED).into());
        };
        let name = &rest[open + 1..open + close];
        let seg = match name {
            "conn" => Seg::Conn,
            "db" => Seg::Db,
            "task" => Seg::Task,
            "coll" => Seg::Coll,
            d if is_date(d) => Seg::Date(d.to_owned()),
            other => return Err(tr!(SCHEDULE_UNKNOWN_FIELD_OTHER, other)),
        };
        if !lit.is_empty() {
            segs.push(Seg::Lit(std::mem::take(&mut lit)));
        }
        segs.push(seg);
        rest = &rest[open + close + 1..];
    }
    lit.push_str(rest);
    if lit.contains('}') {
        return Err(trs!(SCHEDULE_HAS_NO_MATCHING).into());
    }
    if !lit.is_empty() {
        segs.push(Seg::Lit(lit));
    }
    Ok(segs)
}

/// Date tokens in a field, in order; `None` if it is not a date field.
fn date_tokens(s: &str) -> Option<Vec<&str>> {
    let mut out = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        let tok = ["yyyy", "yy", "MM", "dd", "HH", "mm", "ss"]
            .into_iter()
            .find(|t| rest.starts_with(t))
            .or_else(|| {
                let c = rest.chars().next()?;
                matches!(c, '_' | '-' | '.' | ' ').then(|| &rest[..1])
            })?;
        out.push(tok);
        rest = &rest[tok.len()..];
    }
    out.iter().any(|t| t.len() > 1).then_some(out)
}

fn is_date(s: &str) -> bool {
    date_tokens(s).is_some()
}

fn format_date(pattern: &str, t: &LocalParts) -> String {
    let mut out = String::new();
    for tok in date_tokens(pattern).unwrap_or_default() {
        match tok {
            "yyyy" => out.push_str(&format!("{:04}", t.year)),
            "yy" => out.push_str(&format!("{:02}", t.year.rem_euclid(100))),
            "MM" => out.push_str(&format!("{:02}", t.month)),
            "dd" => out.push_str(&format!("{:02}", t.day)),
            "HH" => out.push_str(&format!("{:02}", t.hour)),
            "mm" => out.push_str(&format!("{:02}", t.minute)),
            "ss" => out.push_str(&format!("{:02}", t.second)),
            sep => out.push_str(sep),
        }
    }
    out
}

/// A name field's value made safe for a file name.
pub fn safe(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    if out.starts_with('.') {
        out.replace_range(..1, "_");
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}

/// The template as files are named: `.gz` added when compressing and it is not there.
pub fn effective(template: &str, gzip: bool) -> String {
    let t = template.trim();
    if gzip && !t.to_ascii_lowercase().ends_with(".gz") {
        format!("{t}.gz")
    } else {
        t.to_owned()
    }
}

/// Checks a template; the error is for people.
pub fn validate(template: &str, needs_coll: bool) -> Result<(), String> {
    let t = template.trim();
    if t.is_empty() {
        return Err(trs!(SCHEDULE_FILE_NAME_TEMPLATE_CANT_EMPTY).into());
    }
    if t.contains('/') || t.contains('\\') {
        return Err(trs!(SCHEDULE_FILE_NAME_TEMPLATE_CANT_CONTAIN).into());
    }
    if t.starts_with('.') {
        return Err(trs!(SCHEDULE_FILE_NAME_CANT_START_WOULD).into());
    }
    let segs = parse(t)?;
    if crate::platform::WINDOWS && segs.iter().any(|s| matches!(s, Seg::Lit(l) if names::has_forbidden(l))) {
        return Err(trs!(SCHEDULE_FILE_NAME_CHARS).into());
    }
    let has_date = segs.iter().any(|s| matches!(s, Seg::Date(_)));
    if !has_date {
        return Err(trs!(SCHEDULE_FILE_NAME_NEEDS_DATE_TIME).into());
    }
    if needs_coll && !segs.contains(&Seg::Coll) {
        return Err(trs!(SCHEDULE_SEVERAL_COLLECTIONS_CHOSEN_FILE_NAME).into());
    }
    // Two fields next to each other cannot be told apart when matching old files.
    for w in segs.windows(2) {
        if !matches!(w[0], Seg::Lit(_))
            && !matches!(w[1], Seg::Lit(_))
            && (w[0] == Seg::Coll || w[1] == Seg::Coll)
        {
            return Err(trs!(SCHEDULE_COLL_NEEDS_SEPARATOR_E_G).into());
        }
    }
    Ok(())
}

/// The file name for a run at `t` (and a collection, for MongoDB).
pub fn render(
    template: &str,
    vars: &Vars,
    coll: Option<&str>,
    t: &LocalParts,
) -> Result<String, String> {
    let mut out = String::new();
    for seg in parse(template.trim())? {
        match seg {
            Seg::Lit(s) => out.push_str(&s),
            Seg::Conn => out.push_str(&safe(&vars.conn)),
            Seg::Db => out.push_str(&safe(&vars.db)),
            Seg::Task => out.push_str(&safe(&vars.task)),
            Seg::Coll => out.push_str(&safe(coll.unwrap_or(""))),
            Seg::Date(p) => out.push_str(&format_date(&p, t)),
        }
    }
    Ok(names::for_system(out))
}

/// [`render`] for one of several collections of a run: when `names` already has the file name
/// (`Foo` and `foo`), the collection's part gets ` (2)`, so the name still fits the template.
pub fn render_distinct(
    template: &str,
    vars: &Vars,
    coll: Option<&str>,
    t: &LocalParts,
    names: &mut Distinct,
) -> Result<String, String> {
    let mut name = render(template, vars, coll, t)?;
    let Some(c) = coll else { return Ok(name) };
    let mut n = 1u32;
    while !names.take(&name) {
        // A template without {coll} would give the same name for ever.
        validate(template, true)?;
        n += 1;
        name = render(template, vars, Some(&format!("{c} ({n})")), t)?;
    }
    Ok(name)
}

/// Whether `name` is a name this template produces for these values; `Some(collection)`
/// (empty without `{coll}`) when it is.
pub fn matches(template: &str, vars: &Vars, name: &str) -> Option<String> {
    let segs = parse(template.trim()).ok()?;
    let mut coll = None;
    if match_from(&segs, vars, name, &mut coll) {
        return Some(coll.unwrap_or_default());
    }
    // Windows: `_con.2026.sql` was written for `con.2026.sql`.
    let plain = name.strip_prefix('_').filter(|n| crate::platform::WINDOWS && names::is_reserved(n))?;
    match_from(&segs, vars, plain, &mut coll).then(|| coll.unwrap_or_default())
}

fn match_from(segs: &[Seg], vars: &Vars, s: &str, coll: &mut Option<String>) -> bool {
    let Some((first, rest)) = segs.split_first() else {
        return s.is_empty();
    };
    let mut fixed = |v: &str| -> bool {
        let v = safe(v);
        s.starts_with(&v) && match_from(rest, vars, &s[v.len()..], coll)
    };
    match first {
        Seg::Lit(l) => s.starts_with(l.as_str()) && match_from(rest, vars, &s[l.len()..], coll),
        Seg::Conn => fixed(&vars.conn),
        Seg::Db => fixed(&vars.db),
        Seg::Task => fixed(&vars.task),
        Seg::Date(p) => {
            let mut at = 0;
            for tok in date_tokens(p).unwrap_or_default() {
                let width = match tok {
                    "yyyy" => 4,
                    "yy" | "MM" | "dd" | "HH" | "mm" | "ss" => 2,
                    _ => {
                        if !s[at..].starts_with(tok) {
                            return false;
                        }
                        at += tok.len();
                        continue;
                    }
                };
                let part = s.get(at..at + width);
                if !part.is_some_and(|d| d.bytes().all(|b| b.is_ascii_digit())) {
                    return false;
                }
                at += width;
            }
            match_from(rest, vars, &s[at..], coll)
        }
        Seg::Coll => {
            // Shortest first; a collection name is not empty.
            for (i, _) in s
                .char_indices()
                .skip(1)
                .chain(std::iter::once((s.len(), ' ')))
            {
                let mut c = None;
                if match_from(rest, vars, &s[i..], &mut c) {
                    *coll = Some(s[..i].to_owned());
                    return true;
                }
            }
            false
        }
    }
}

/// A file a task wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Output {
    pub path: String,
    /// When the run that wrote it started (Unix seconds).
    pub at: i64,
    /// MongoDB collection (one file each); empty otherwise. Retention counts per group.
    #[serde(default)]
    pub group: String,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Retention {
    /// Keep every file.
    All,
    /// The newest N files (per collection).
    Count { n: u32 },
    /// Files of the last N days.
    Days { n: u32 },
}

/// Which recorded outputs the policy removes at `now`. The files of the newest run are always
/// kept, so a policy can never delete what was just written.
pub fn expired(outputs: &[Output], policy: Retention, now: i64) -> Vec<Output> {
    let newest = outputs.iter().map(|o| o.at).max();
    let mut out = Vec::new();
    match policy {
        Retention::All => {}
        Retention::Days { n } => {
            let cutoff = now - n.max(1) as i64 * 86_400;
            out.extend(
                outputs
                    .iter()
                    .filter(|o| o.at < cutoff && Some(o.at) != newest)
                    .cloned(),
            );
        }
        Retention::Count { n } => {
            let mut groups: Vec<&str> = outputs.iter().map(|o| o.group.as_str()).collect();
            groups.sort_unstable();
            groups.dedup();
            for g in groups {
                let mut files: Vec<&Output> = outputs.iter().filter(|o| o.group == g).collect();
                files.sort_by(|a, b| b.at.cmp(&a.at).then(b.path.cmp(&a.path)));
                out.extend(
                    files
                        .into_iter()
                        .skip(n.max(1) as usize)
                        .filter(|o| Some(o.at) != newest)
                        .cloned(),
                );
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collections_of_one_run_get_files_of_their_own() {
        let v = Vars { conn: "m".into(), db: "shop".into(), task: "t".into() };
        let tpl = "{db}_{coll}_{yyyyMMdd}.jsonl";
        let mut names = Distinct::default();
        let mut r = |c: &str| render_distinct(tpl, &v, Some(c), &t(2026, 12, 16, 1, 2), &mut names).unwrap();
        let all = ["Foo", "foo", "a/b", "a:b", "bar"].map(&mut r);
        assert_eq!(all, ["shop_Foo_20261216.jsonl", "shop_foo (2)_20261216.jsonl", "shop_a_b_20261216.jsonl", "shop_a_b (2)_20261216.jsonl", "shop_bar_20261216.jsonl"]);
        // Old ones are still recognized, so the retention policy removes them too.
        for n in &all {
            assert!(matches(tpl, &v, n).is_some(), "{n}");
        }
    }

    fn t(y: i64, mo: u32, d: u32, h: u32, mi: u32) -> LocalParts {
        LocalParts {
            year: y,
            month: mo,
            day: d,
            hour: h,
            minute: mi,
            second: 7,
        }
    }

    fn vars() -> Vars {
        Vars {
            conn: "本地 PG".into(),
            db: "shop/main".into(),
            task: "nightly".into(),
        }
    }

    #[test]
    fn renders_names() {
        let n = render(
            "{conn}_{db}_{yyyyMMdd_HHmm}.sql.gz",
            &vars(),
            None,
            &t(2026, 3, 8, 3, 5),
        )
        .unwrap();
        assert_eq!(n, "本地 PG_shop_main_20260308_0305.sql.gz");
        let n = render(
            "{task}-{coll}-{yy-MM-dd HHmmss}.jsonl",
            &vars(),
            Some("users"),
            &t(2026, 12, 1, 23, 59),
        )
        .unwrap();
        assert_eq!(n, "nightly-users-26-12-01 235907.jsonl");
        assert_eq!(safe(".hidden"), "_hidden");
        assert_eq!(effective("a_{yyyy}.sql", true), "a_{yyyy}.sql.gz");
        assert_eq!(effective("a_{yyyy}.sql.GZ", true), "a_{yyyy}.sql.GZ");
        assert_eq!(effective("a_{yyyy}.sql", false), "a_{yyyy}.sql");
    }

    #[test]
    fn validates_templates() {
        assert!(validate("{conn}_{yyyyMMdd_HHmm}.sql", false).is_ok());
        // Whole messages: a stray brace in a message shows here.
        for (tpl, coll, want) in [
            ("", false, "文件名模板不能为空"),
            ("a/{yyyy}.sql", false, "文件名模板里不能有 /"),
            (".{yyyy}.sql", false, "文件名不能以 . 开头（会成为隐藏文件）"),
            (
                "{conn}.sql",
                false,
                "文件名里要有日期时间（比如 {yyyyMMdd_HHmm}），否则每次都会是同一个文件名",
            ),
            ("{conn}_{when}.sql", false, "不认识的字段 {when}"),
            ("{conn_{yyyy}.sql", false, "不认识的字段 {conn_{yyyy}"),
            ("{yyyy}}.sql", false, "有 } 没有配对的 {"),
            (
                "{db}_{yyyyMMdd}.jsonl",
                true,
                "选了多个集合时，文件名里要有 {coll}（每个集合一个文件）",
            ),
            (
                "{db}{coll}{yyyyMMdd}.jsonl",
                true,
                "{coll} 和别的字段之间要有分隔符（比如 _）",
            ),
        ] {
            let e = validate(tpl, coll).unwrap_err();
            assert_eq!(e, want, "{tpl}");
        }
        let en = crate::i18n::with_lang(crate::i18n::Lang::En, || {
            validate("{conn}_{when}.sql", false).unwrap_err()
        });
        assert_eq!(en, "Unknown field {when}");
    }

    #[test]
    fn matches_only_this_tasks_names() {
        let tpl = "{conn}_{db}_{yyyyMMdd_HHmm}.sql.gz";
        let v = vars();
        assert_eq!(
            matches(tpl, &v, "本地 PG_shop_main_20260308_0305.sql.gz"),
            Some(String::new())
        );
        for other in [
            "本地 PG_shop_main_20260308_0305.sql",   // not compressed
            "本地 PG_shop_main_2026030_0305.sql.gz", // a digit short
            "本地 PG_shop_main_20260308_0305.sql.gz.bak",
            "别的连接_shop_main_20260308_0305.sql.gz",
            "本地 PG_shop_main_2026O308_0305.sql.gz", // letter O
            "notes.txt",
        ] {
            assert_eq!(matches(tpl, &v, other), None, "{other}");
        }
        let tpl = "{db}_{coll}_{yyyyMMdd}.jsonl";
        assert_eq!(
            matches(tpl, &v, "shop_main_user_events_20261211.jsonl"),
            Some("user_events".into())
        );
        assert_eq!(matches(tpl, &v, "shop_main__20261211.jsonl"), None);
    }

    fn out(path: &str, at: i64, group: &str) -> Output {
        Output {
            path: path.into(),
            at,
            group: group.into(),
            size: 1,
        }
    }

    #[test]
    fn retention_keeps_the_newest() {
        let day = 86_400;
        let list: Vec<Output> = (0..6).map(|i| out(&format!("f{i}"), i * day, "")).collect();
        let gone = expired(&list, Retention::Count { n: 3 }, 6 * day);
        assert_eq!(
            gone.iter().map(|o| o.path.as_str()).collect::<Vec<_>>(),
            ["f2", "f1", "f0"]
        );
        let gone = expired(&list, Retention::Days { n: 2 }, 5 * day - 10);
        assert_eq!(
            gone.iter().map(|o| o.path.as_str()).collect::<Vec<_>>(),
            ["f0", "f1", "f2"]
        );
        assert!(expired(&list, Retention::All, 100 * day).is_empty());
        // Even "keep 1 day" a year later keeps the newest run's files.
        let gone = expired(&list, Retention::Days { n: 1 }, 400 * day);
        assert_eq!(gone.len(), 5);
        assert!(!gone.iter().any(|o| o.path == "f5"));
        // Per collection.
        let mut list = vec![
            out("a1", 1, "a"),
            out("a2", 2, "a"),
            out("b1", 1, "b"),
            out("b2", 2, "b"),
        ];
        list.push(out("a3", 3, "a"));
        let gone = expired(&list, Retention::Count { n: 1 }, 10);
        let mut names: Vec<_> = gone.iter().map(|o| o.path.as_str()).collect();
        names.sort();
        assert_eq!(names, ["a1", "a2", "b1"]);
    }
}
