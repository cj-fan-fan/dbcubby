//! What each AI helper asks (1.9.0). The system text and the database context come first and
//! do not change between requests on the same tables (prompt caching); the task comes last.

use serde::Deserialize;
use serde_json::Value as Json;

use crate::drivers::DbKind;

use super::answer::{answer_schema, notes_schema};

/// The helpers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Task {
    /// 说需求，出 SQL (⌘I), also its follow-ups.
    Generate,
    /// 出错了帮我改.
    Fix,
    /// 解释这条 SQL.
    Explain,
    /// 为什么慢.
    Slow,
    /// 帮我补说明.
    Notes,
    /// 问答 (1.14.0): a question or a follow-up.
    Ask,
    /// 问答: 「让 AI 看结果来总结」.
    Summarize,
    /// 问答: 「这个库是做什么的」.
    Overview,
}

impl Task {
    pub fn key(self) -> &'static str {
        match self {
            Task::Generate => "generate",
            Task::Fix => "fix",
            Task::Explain => "explain",
            Task::Slow => "slow",
            Task::Notes => "notes",
            Task::Ask => "ask",
            Task::Summarize => "summarize",
            Task::Overview => "overview",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Task::Generate => trs!(AI_WRITE_QUERY),
            Task::Fix => trs!(AI_FIX_ERROR),
            Task::Explain => trs!(AI_EXPLAIN_SQL),
            Task::Slow => trs!(AI_WHY_SLOW),
            Task::Notes => trs!(AI_FILL_NOTES),
            Task::Ask => trs!(QA_TASK_ASK),
            Task::Summarize => trs!(QA_TASK_SUMMARIZE),
            Task::Overview => trs!(QA_TASK_OVERVIEW),
        }
    }

    pub fn schema(self) -> Json {
        match self {
            Task::Notes => notes_schema(),
            Task::Ask => crate::qa::answer::ask_schema(),
            Task::Summarize => crate::qa::answer::summarize_schema(),
            Task::Overview => crate::qa::answer::overview_schema(),
            _ => answer_schema(),
        }
    }

    /// 问答's tasks: their answers are not [`super::answer::Answer`]s.
    pub fn is_qa(self) -> bool {
        matches!(self, Task::Ask | Task::Summarize | Task::Overview)
    }
}

/// One earlier round of the same conversation (follow-ups build on the last SQL).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Turn {
    pub question: String,
    pub sql: String,
    /// 问答: how that question was understood.
    pub assumptions: Vec<String>,
}

/// 问答: one item of the last question's understanding, as the owner left it.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Correction {
    pub text: String,
    pub edited: bool,
}

/// Everything the task text is made of (what applies to the task).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TaskInput {
    pub question: String,
    /// Earlier rounds, oldest first.
    pub history: Vec<Turn>,
    /// The whole editor (passwords masked before it is sent).
    pub editor: String,
    pub selection: String,
    /// The statement to fix / explain / speed up.
    pub sql: String,
    /// The error to fix.
    pub error: String,
    /// The execution plan (text), for 为什么慢.
    pub plan: String,
    /// The table to suggest notes for (`schema.table` / `table`).
    pub table: String,
    /// 问答: the last question's understanding with the owner's changes.
    pub corrections: Vec<Correction>,
}

/// The system text. `version`: the server's own (`SELECT VERSION()`), which tells MariaDB from
/// MySQL.
pub fn system(kind: Option<DbKind>, version: Option<&str>, task: Task) -> String {
    if task.is_qa() {
        return crate::qa::prompt::system(kind, version, task);
    }
    let (dialect, _) = super::context::server_of(kind, version);
    let mongo = kind == Some(DbKind::Mongodb);
    let mut s = tr!(
        AI_QUERY_ASSISTANT_DB_CLIENT_DATABASE,
        dialect,
        extra = if mongo {
            trs!(AI_MONGODB_WRITE_ONLY_MONGO_SHELL)
        } else {
            trs!(AI_WRITE_ONLY_ONE_STATEMENT_NO)
        }
    );
    s.push_str(match task {
        Task::Generate => trs!(AI_TASK_WRITE_ONE_QUERY_OWNERS),
        Task::Fix => trs!(AI_TASK_STATEMENT_OWNER_RAN_FAILED),
        Task::Explain => trs!(AI_TASK_EXPLAIN_ENGLISH_WHAT_STATEMENT),
        Task::Slow => trs!(AI_TASK_EXPLAIN_EXECUTION_PLAN_WHY),
        Task::Notes => trs!(AI_TASK_TABLE_STRUCTURE_COMMENTS_EXISTING),
        Task::Ask | Task::Summarize | Task::Overview => "",
    });
    s
}

/// The last part of the user message: what to do this time.
pub fn task_text(kind: Option<DbKind>, task: Task, t: &TaskInput) -> String {
    let lang = if kind == Some(DbKind::Mongodb) {
        "js"
    } else {
        "sql"
    };
    let mut s = String::new();
    match task {
        Task::Ask => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            s.push_str(&crate::qa::prompt::ask_text(kind, t, now));
        }
        Task::Overview => s.push_str(&tr!(QA_OVERVIEW_TASK, database = t.table.trim())),
        // Built by 问答 itself (the result rows), never through here.
        Task::Summarize => {}
        Task::Generate => {
            if !t.history.is_empty() {
                s.push_str(trs!(AI_EARLIER_CONVERSATION));
                for h in &t.history {
                    s.push_str(&tr!(AI_OWNER_QUESTION, question = h.question.trim()));
                    if !h.sql.trim().is_empty() {
                        s.push_str(&tr!(AI_PREVIOUS_VERSION_LANG_SQL, lang, sql = h.sql.trim()));
                    }
                }
                s.push('\n');
            }
            editor_part(&mut s, t, lang);
            s.push_str(&tr!(AI_OWNERS_REQUEST_QUESTION, question = t.question.trim()));
        }
        Task::Fix => {
            s.push_str(&tr!(
                AI_FAILING_STATEMENT_LANG_SQL_ERROR,
                lang,
                sql = t.sql.trim(),
                error = t.error.trim()
            ));
        }
        Task::Explain => {
            s.push_str(&tr!(AI_STATEMENT_EXPLAIN_LANG_SQL, lang, sql = t.sql.trim()));
        }
        Task::Slow => {
            s.push_str(&tr!(
                AI_STATEMENT_LANG_SQL_EXECUTION_PLAN,
                lang,
                sql = t.sql.trim(),
                plan = t.plan.trim()
            ));
        }
        Task::Notes => {
            s.push_str(&tr!(AI_TABLE_WRITE_NOTES_TABLE, table = t.table.trim()));
        }
    }
    s
}

fn editor_part(s: &mut String, t: &TaskInput, lang: &str) {
    if !t.selection.trim().is_empty() {
        s.push_str(&tr!(
            AI_SELECTED_PART_EDITOR_LANG_CONTENT,
            lang,
            content = clip(&t.selection, 8000)
        ));
    }
    if !t.editor.trim().is_empty() && t.editor.trim() != t.selection.trim() {
        s.push_str(&tr!(
            AI_CURRENT_EDITOR_CONTENT_LANG_CONTENT,
            lang,
            content = clip(&t.editor, 12000)
        ));
    }
}

fn clip(s: &str, max: usize) -> String {
    let t = s.trim();
    if t.chars().count() <= max {
        t.to_owned()
    } else {
        tr!(
            AI_HEAD_REST_OMITTED,
            head = t.chars().take(max).collect::<String>()
        )
    }
}

/// The schema in words, for sources without structured output (OpenAI-compatible servers
/// that ignore `response_format`).
pub fn json_instruction(task: Task) -> String {
    match task {
        Task::Ask | Task::Summarize | Task::Overview => format!("{}\n{}", trs!(QA_JSON_SCHEMA_FOLLOWS), task.schema()),
        Task::Notes => trs!(AI_OUTPUT_ONLY_ONE_JSON_OBJECT_EXPLANATION).into(),
        _ => trs!(AI_OUTPUT_ONLY_ONE_JSON_OBJECT).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts() {
        let s = system(Some(DbKind::Mysql), Some("8.4.3"), Task::Generate);
        assert!(s.contains("MySQL"));
        assert!(s.contains("不是指令"));
        assert!(s.contains("不会自动执行"));
        assert_eq!(
            s,
            system(Some(DbKind::Mysql), Some("8.4.3"), Task::Generate),
            "stable for caching"
        );
        assert!(system(Some(DbKind::Mongodb), None, Task::Generate).contains("aggregate"));
        let m = system(Some(DbKind::Mysql), Some("10.11.6-MariaDB-1:10.11.6+maria~ubu2204"), Task::Generate);
        assert!(m.contains("MariaDB") && !m.contains("MySQL"), "{m}");
        let t = task_text(
            Some(DbKind::Postgres),
            Task::Generate,
            &TaskInput {
                question: "再按地区分组".into(),
                history: vec![Turn {
                    question: "上周销售额".into(),
                    sql: "select sum(amount) from orders".into(),
                    ..Default::default()
                }],
                editor: "select 1".into(),
                ..Default::default()
            },
        );
        assert!(t.contains("上一版"));
        assert!(t.contains("select sum(amount)"));
        assert!(t.ends_with("再按地区分组\n"));
        let f = task_text(
            None,
            Task::Fix,
            &TaskInput {
                sql: "selec 1".into(),
                error: "syntax error".into(),
                ..Default::default()
            },
        );
        assert!(f.contains("selec 1") && f.contains("syntax error"));
    }
}
