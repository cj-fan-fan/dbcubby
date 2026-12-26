//! The answers 问答 asks for, and reading them (`ai::answer::parse_object` tolerates fences
//! and words around the JSON). The answer is data like any other: only these fields are
//! read; the SQL in it goes through every check before anything runs.

#![deny(clippy::indexing_slicing, clippy::unwrap_used, clippy::expect_used)]

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};

/// Longest text kept from any answer field (it's shown as plain text).
const MAX_FIELD: usize = 4000;
const MAX_SQL: usize = 64 * 1024;
const MAX_ITEMS: usize = 20;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ChartHint {
    /// none / bar / line / pie.
    #[serde(rename = "type")]
    pub kind: String,
    pub x: String,
    pub y: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct QaAnswer {
    pub understood: bool,
    pub explanation: String,
    pub assumptions: Vec<String>,
    pub sql: String,
    /// What the AI says; never used to decide anything (the app checks for itself).
    pub writes: bool,
    pub effect: String,
    pub summary: String,
    pub empty_summary: String,
    pub shape: String,
    pub chart: ChartHint,
}

pub fn ask_schema() -> Json {
    json!({
        "type": "object",
        "properties": {
            "understood": {"type": "boolean"},
            "explanation": {"type": "string"},
            "assumptions": {"type": "array", "items": {"type": "string"}},
            "sql": {"type": "string"},
            "writes": {"type": "boolean"},
            "effect": {"type": "string"},
            "summary": {"type": "string"},
            "emptySummary": {"type": "string"},
            "shape": {"type": "string", "enum": ["single", "list", "trend", "table"]},
            "chart": {
                "type": "object",
                "properties": {
                    "type": {"type": "string", "enum": ["none", "bar", "line", "pie"]},
                    "x": {"type": "string"},
                    "y": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["type", "x", "y"],
                "additionalProperties": false
            }
        },
        "required": ["understood", "explanation", "assumptions", "sql", "writes", "effect", "summary", "emptySummary", "shape", "chart"],
        "additionalProperties": false
    })
}

pub fn summarize_schema() -> Json {
    json!({
        "type": "object",
        "properties": {"summary": {"type": "string"}},
        "required": ["summary"],
        "additionalProperties": false
    })
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Entity {
    pub name: String,
    pub tables: Vec<String>,
    pub description: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Important {
    pub table: String,
    pub why: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TableLine {
    pub table: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OverviewAnswer {
    pub purpose: String,
    pub entities: Vec<Entity>,
    pub relations: Vec<String>,
    pub important: Vec<Important>,
    pub table_notes: Vec<TableLine>,
}

pub fn overview_schema() -> Json {
    let s = json!({"type": "string"});
    json!({
        "type": "object",
        "properties": {
            "purpose": s,
            "entities": {"type": "array", "items": {"type": "object", "properties": {
                "name": s, "tables": {"type": "array", "items": s}, "description": s},
                "required": ["name", "tables", "description"], "additionalProperties": false}},
            "relations": {"type": "array", "items": s},
            "important": {"type": "array", "items": {"type": "object", "properties": {"table": s, "why": s},
                "required": ["table", "why"], "additionalProperties": false}},
            "tableNotes": {"type": "array", "items": {"type": "object", "properties": {"table": s, "text": s},
                "required": ["table", "text"], "additionalProperties": false}}
        },
        "required": ["purpose", "entities", "relations", "important", "tableNotes"],
        "additionalProperties": false
    })
}

fn cut(s: &str, max: usize) -> String {
    s.trim().chars().take(max).collect()
}

fn str_of(v: &Json, k: &str) -> String {
    v.get(k).and_then(Json::as_str).map(|s| cut(s, MAX_FIELD)).unwrap_or_default()
}

fn strings(v: &Json, k: &str) -> Vec<String> {
    match v.get(k) {
        Some(Json::Array(a)) => a.iter().filter_map(Json::as_str).map(|s| cut(s, MAX_FIELD)).filter(|s| !s.is_empty()).take(MAX_ITEMS).collect(),
        Some(Json::String(t)) => t.lines().map(|l| cut(l.trim_start_matches(['-', '*', ' ']), MAX_FIELD)).filter(|s| !s.is_empty()).take(MAX_ITEMS).collect(),
        _ => Vec::new(),
    }
}

pub fn parse_ask(text: &str) -> Option<QaAnswer> {
    let v = crate::ai::answer::parse_object(text)?;
    let chart = v.get("chart").cloned().unwrap_or(Json::Null);
    let shape = str_of(&v, "shape");
    let kind = str_of(&chart, "type");
    // Line ends as one `\n`: a lone `\r` ends a PostgreSQL `--` comment but not a MySQL one,
    // and doesn't break the line on the card. What is shown, judged and run
    // is then the same text.
    let sql = v.get("sql").and_then(Json::as_str).map(|s| cut(&s.replace("\r\n", "\n").replace('\r', "\n"), MAX_SQL)).unwrap_or_default();
    Some(QaAnswer {
        understood: v.get("understood").and_then(Json::as_bool).unwrap_or(!sql.is_empty()),
        explanation: str_of(&v, "explanation"),
        assumptions: strings(&v, "assumptions"),
        writes: v.get("writes").and_then(Json::as_bool).unwrap_or(false),
        effect: str_of(&v, "effect"),
        summary: str_of(&v, "summary"),
        empty_summary: str_of(&v, "emptySummary"),
        shape: if ["single", "list", "trend", "table"].contains(&shape.as_str()) { shape } else { "table".into() },
        chart: ChartHint {
            kind: if ["bar", "line", "pie"].contains(&kind.as_str()) { kind } else { "none".into() },
            x: str_of(&chart, "x"),
            y: strings(&chart, "y"),
        },
        sql,
    })
}

pub fn parse_summary(text: &str) -> Option<String> {
    let v = crate::ai::answer::parse_object(text)?;
    let s = str_of(&v, "summary");
    (!s.is_empty()).then(|| s.chars().take(600).collect())
}

pub fn parse_overview(text: &str) -> Option<OverviewAnswer> {
    let v = crate::ai::answer::parse_object(text)?;
    let objs = |k: &str| match v.get(k) {
        Some(Json::Array(a)) => a.iter().take(60).cloned().collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    Some(OverviewAnswer {
        purpose: str_of(&v, "purpose"),
        entities: objs("entities")
            .iter()
            .map(|e| Entity { name: str_of(e, "name"), tables: strings(e, "tables"), description: str_of(e, "description") })
            .collect(),
        relations: strings(&v, "relations"),
        important: objs("important").iter().map(|e| Important { table: str_of(e, "table"), why: str_of(e, "why") }).collect(),
        table_notes: objs("tableNotes").iter().map(|e| TableLine { table: str_of(e, "table"), text: str_of(e, "text") }).collect(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn reads_answers() {
        let a = parse_ask(r#"```json
{"understood":true,"explanation":"e","assumptions":["a","b"],"sql":"select 1 as n","writes":false,"effect":"","summary":"有 {n} 个","emptySummary":"没有","shape":"weird","chart":{"type":"line","x":"d","y":["n"]},"extra":"ignored"}
```"#)
        .unwrap();
        assert_eq!(a.sql, "select 1 as n");
        // Line ends become `\n`.
        let cr = parse_ask(r#"{"sql":"UPDATE t SET x = x WHERE x = 1 -- x\r; DROP TABLE t\r\nSELECT 1"}"#).unwrap();
        assert_eq!(cr.sql, "UPDATE t SET x = x WHERE x = 1 -- x\n; DROP TABLE t\nSELECT 1");
        assert_eq!(a.shape, "table");
        assert_eq!(a.chart.kind, "line");
        assert_eq!(a.assumptions.len(), 2);
        assert!(parse_ask("no json").is_none());
        let b = parse_ask(r#"{"sql":"select 1","assumptions":"- x\n- y","chart":{"type":"<script>"}}"#).unwrap();
        assert!(b.understood);
        assert_eq!(b.assumptions, vec!["x", "y"]);
        assert_eq!(b.chart.kind, "none");
        assert_eq!(parse_summary(r#"{"summary":"  上周 3 单 "}"#).unwrap(), "上周 3 单");
        let o = parse_overview(r#"{"purpose":"p","entities":[{"name":"用户","tables":["users"],"description":"d"}],"relations":["r"],"important":[{"table":"users","why":"w"}],"tableNotes":[{"table":"users","text":"t"}]}"#).unwrap();
        assert_eq!(o.entities[0].tables, vec!["users"]);
        assert_eq!(o.table_notes[0].text, "t");
    }
}
