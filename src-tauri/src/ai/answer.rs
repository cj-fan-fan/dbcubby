//! Reading the model's answer: the JSON object the prompt asks for (SQL, explanation,
//! assumptions), also while it is still arriving (the explanation is shown as it streams).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};

/// What every SQL task answers with. `explanation` comes first in the schema so it streams
/// before the SQL.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Answer {
    pub explanation: String,
    pub assumptions: Vec<String>,
    /// Empty when the task has no SQL (explain) or the model could not write one.
    pub sql: String,
}

pub fn answer_schema() -> Json {
    json!({
        "type": "object",
        "properties": {
            "explanation": {"type": "string", "description": trs!(AI_ONE_TWO_ENGLISH_SENTENCES_WHAT)},
            "assumptions": {"type": "array", "items": {"type": "string"}, "description": trs!(AI_ASSUMPTIONS_MADE_ONE_SENTENCE_EACH)},
            "sql": {"type": "string", "description": trs!(AI_COMPLETE_STATEMENT_EMPTY_IF_NONE)}
        },
        "required": ["explanation", "assumptions", "sql"],
        "additionalProperties": false
    })
}

/// Notes the AI suggests for one table.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct NotesAnswer {
    pub explanation: String,
    pub table_text: String,
    pub columns: Vec<ColumnSuggestion>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ColumnSuggestion {
    pub name: String,
    pub meaning: String,
    pub unit: String,
    pub values: Vec<ValueSuggestion>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ValueSuggestion {
    pub value: String,
    pub label: String,
}

pub fn notes_schema() -> Json {
    json!({
        "type": "object",
        "properties": {
            "explanation": {"type": "string"},
            "tableText": {"type": "string"},
            "columns": {"type": "array", "items": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "meaning": {"type": "string"},
                    "unit": {"type": "string"},
                    "values": {"type": "array", "items": {
                        "type": "object",
                        "properties": {"value": {"type": "string"}, "label": {"type": "string"}},
                        "required": ["value", "label"],
                        "additionalProperties": false
                    }}
                },
                "required": ["name", "meaning", "unit", "values"],
                "additionalProperties": false
            }}
        },
        "required": ["explanation", "tableText", "columns"],
        "additionalProperties": false
    })
}

/// The JSON object in a model's text: as is, inside a ```json fence, or between the first
/// `{` and the last `}` (local models sometimes add words around it).
pub fn parse_object(text: &str) -> Option<Json> {
    let t = text.trim();
    if let Ok(v @ Json::Object(_)) = serde_json::from_str::<Json>(t) {
        return Some(v);
    }
    let start = t.find('{')?;
    let end = t.rfind('}')?;
    if end <= start {
        return None;
    }
    match serde_json::from_str::<Json>(&t[start..=end]) {
        Ok(v @ Json::Object(_)) => Some(v),
        _ => None,
    }
}

pub fn parse_answer(text: &str) -> Option<Answer> {
    let v = parse_object(text)?;
    let s = |k: &str| {
        v.get(k)
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let assumptions = match v.get("assumptions") {
        Some(Json::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str())
            .map(|x| x.trim().to_owned())
            .filter(|x| !x.is_empty())
            .collect(),
        // Some local models give the assumptions as one string.
        Some(Json::String(t)) => t
            .lines()
            .map(|l| {
                l.trim()
                    .trim_start_matches(['-', '*', '•'])
                    .trim()
                    .to_owned()
            })
            .filter(|l| !l.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    let a = Answer {
        explanation: s("explanation").trim().to_owned(),
        assumptions,
        sql: strip_fence(&s("sql")),
    };
    if a.explanation.is_empty() && a.sql.is_empty() {
        return None;
    }
    Some(a)
}

/// ```sql … ``` around the statement.
fn strip_fence(s: &str) -> String {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix("```") {
        let rest = rest.split_once('\n').map(|(_, r)| r).unwrap_or("");
        return rest.trim_end().trim_end_matches("```").trim().to_owned();
    }
    t.to_owned()
}

/// The value of string field `key` in a JSON object that is still arriving: what has been
/// written of it so far, decoded. `None` until the field starts.
pub fn partial_string(buf: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let mut from = 0;
    let at = loop {
        let i = buf[from..].find(&pat)? + from;
        // A key is followed by `:`; the same text inside a value is not.
        let rest = buf[i + pat.len()..].trim_start();
        if rest.starts_with(':') {
            break i + pat.len();
        }
        from = i + pat.len();
    };
    let rest = buf[at..].trim_start().strip_prefix(':')?.trim_start();
    let body = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => {}
                Some('b') | Some('f') => {}
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if hex.len() < 4 {
                        return Some(out);
                    }
                    if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                        out.push(ch);
                    }
                }
                Some(other) => out.push(other),
                None => return Some(out),
            },
            c => out.push(c),
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_answers() {
        let a = parse_answer(
            r#"{"explanation":"按地区汇总","assumptions":["上周 = 周一到周日"],"sql":"select 1"}"#,
        )
        .unwrap();
        assert_eq!(a.sql, "select 1");
        assert_eq!(a.assumptions.len(), 1);
        let a = parse_answer("好的：\n```json\n{\"explanation\":\"x\",\"assumptions\":\"- a\\n- b\",\"sql\":\"```sql\\nselect 2;\\n```\"}\n```").unwrap();
        assert_eq!(a.sql, "select 2;");
        assert_eq!(a.assumptions, vec!["a", "b"]);
        assert!(parse_answer("no json here").is_none());
        assert!(parse_answer("{}").is_none());
    }

    #[test]
    fn partial_strings() {
        assert_eq!(partial_string("{\"expl", "explanation"), None);
        assert_eq!(
            partial_string("{\"explanation\": \"按地", "explanation").as_deref(),
            Some("按地")
        );
        assert_eq!(
            partial_string("{\"explanation\":\"a\\\"b\\n\\u4e2d", "explanation").as_deref(),
            Some("a\"b\n中")
        );
        assert_eq!(
            partial_string("{\"explanation\":\"done\",\"sql\":\"x", "explanation").as_deref(),
            Some("done")
        );
        assert_eq!(
            partial_string(
                "{\"sql\":\"select 'explanation'\",\"explanation\":\"y",
                "explanation"
            )
            .as_deref(),
            Some("y")
        );
        assert_eq!(
            partial_string("{\"explanation\":\"a\\u4e", "explanation").as_deref(),
            Some("a")
        );
    }
}
