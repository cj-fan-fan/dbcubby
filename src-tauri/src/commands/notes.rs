//! Notes about a database (1.8.0): reading and editing them, collecting facts, Markdown
//! export / import, writing them back into the database's comments, and the proposals agents
//! make through MCP. The `*_in` functions take no Tauri state, for the integration tests.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::agent::access::Sensitive;
use crate::agent::sensitive::SensitiveSet;
use crate::agent::{now_ms, Agent};
use crate::drivers::{AnyConnection, DbKind, RelationalConnection};
use crate::error::{DbError, DbResult};
use crate::notes::comments::{self, WriteBackPlan};
use crate::notes::facts::{self, DbFacts, TableFacts};
use crate::notes::merge::{self, MergeSummary};
use crate::notes::proposals::{self, Fields, Proposal};
use crate::notes::{markdown, ColumnNote, DbNotes, Example, Notes, TableNote, TargetKind, Term};
use crate::state::AppState;
use crate::store::config::{ConnectionConfig, Environment};
use crate::store::history::NewEntry;
use crate::store::virtual_relations::{VirtualRelation, VirtualRelations};

/// Sent to the window whenever a database's notes changed (edits, accepted proposals,
/// imports), so caches (sidebar, completion, grids) reload.
pub const EVENT_CHANGED: &str = "notes-changed";
/// Proposals came in or were decided.
pub const EVENT_PROPOSALS: &str = "notes-proposals";
/// Progress of a facts collection.
pub const EVENT_FACTS: &str = "notes-facts";

fn changed(app: &AppHandle, conn_id: &str, database: &str) {
    let _ = app.emit(
        EVENT_CHANGED,
        serde_json::json!({"connId": conn_id, "database": database}),
    );
}

fn store(app: &AppHandle) -> Arc<Notes> {
    app.state::<Arc<Notes>>().inner().clone()
}

/// A connection's sensitive marks (from the agent access settings).
pub fn sensitive_marks(app: &AppHandle, conn_id: &str) -> Vec<Sensitive> {
    marks(app, conn_id)
}

fn marks(app: &AppHandle, conn_id: &str) -> Vec<Sensitive> {
    app.try_state::<Arc<Agent>>()
        .map(|a| a.access.get(conn_id).sensitive)
        .unwrap_or_default()
}

/// Sent once per damaged notes file that was set aside.
pub const EVENT_DAMAGED: &str = "notes-damaged";

fn report_damaged(app: &AppHandle, notes: &Notes) {
    let list = notes.take_damaged();
    if !list.is_empty() {
        let _ = app.emit(EVENT_DAMAGED, serde_json::json!({"files": list}));
    }
}

/// Runs a change of the notes off the async workers (file writes block).
async fn blocking<R: Send + 'static>(
    app: &AppHandle,
    f: impl FnOnce(&Notes) -> DbResult<R> + Send + 'static,
) -> DbResult<R> {
    let notes = store(app);
    crate::i18n::spawn_blocking(move || f(&notes))
        .await
        .map_err(|e| DbError::internal(e.to_string()))?
}

// ---- Reading ------------------------------------------------------------------------------

/// What the notes page of one table shows.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TableView {
    pub note: TableNote,
    pub facts: Option<TableFacts>,
    /// Sensitive columns / fields of this table (the agent marks).
    pub sensitive: Vec<String>,
    pub relations: Vec<VirtualRelation>,
    pub terms: Vec<Term>,
}

#[allow(clippy::too_many_arguments)]
pub fn table_in(
    notes: &Notes,
    vrels: Option<&VirtualRelations>,
    marks: &[Sensitive],
    conn_id: &str,
    database: &str,
    schema: Option<&str>,
    table: &str,
    kind: TargetKind,
) -> TableView {
    let all = notes.get(conn_id, database);
    let note = all
        .table(schema, table)
        .cloned()
        .unwrap_or_else(|| TableNote {
            schema: schema.map(str::to_owned),
            name: table.to_owned(),
            kind,
            ..Default::default()
        });
    let facts = notes.facts(conn_id, database).table(schema, table).cloned();
    let set = SensitiveSet::new(marks);
    let sensitive: Vec<String> = match kind {
        TargetKind::Collection => set.fields(Some(database), table),
        _ => {
            let mut cols: Vec<String> = facts
                .as_ref()
                .map(|f| f.columns.iter().map(|c| c.name.clone()).collect())
                .unwrap_or_default();
            cols.extend(note.columns.iter().map(|c| c.name.clone()));
            cols.extend(
                marks
                    .iter()
                    .filter(|m| m.table.eq_ignore_ascii_case(table))
                    .map(|m| m.name.clone()),
            );
            cols.sort();
            cols.dedup();
            cols.into_iter()
                .filter(|c| set.column(Some(database), schema, table, c))
                .collect()
        }
    };
    let relations = vrels
        .map(|v| {
            let same = |k: &crate::er::model::TableKey| {
                k.name == table
                    && (schema.is_none() || k.schema.is_none() || k.schema.as_deref() == schema)
            };
            v.get(conn_id, database)
                .relations
                .into_iter()
                .filter(|r| same(&r.from) || same(&r.to))
                .collect()
        })
        .unwrap_or_default();
    let display = match schema {
        Some(s) => format!("{s}.{table}"),
        None => table.to_owned(),
    };
    let terms = all
        .terms
        .iter()
        .filter(|t| t.tables.iter().any(|x| x == &display || x == table))
        .cloned()
        .collect();
    TableView {
        note,
        facts,
        sensitive,
        relations,
        terms,
    }
}

#[tauri::command]
pub async fn notes_table(
    app: AppHandle,
    conn_id: String,
    database: String,
    schema: Option<String>,
    table: String,
    kind: Option<TargetKind>,
) -> DbResult<TableView> {
    let vrels = app
        .try_state::<Arc<VirtualRelations>>()
        .map(|v| v.inner().clone());
    let notes = store(&app);
    notes.try_connection(&conn_id)?;
    report_damaged(&app, &notes);
    Ok(table_in(
        &notes,
        vrels.as_deref(),
        &marks(&app, &conn_id),
        &conn_id,
        &database,
        schema.as_deref(),
        &table,
        kind.unwrap_or_default(),
    ))
}

/// The short form of a database's notes, for the sidebar's hover text, SQL completion, the
/// ER diagram, ⌘K and the grids' value hints.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Brief {
    pub tables: Vec<BriefTable>,
    pub terms: Vec<BriefTerm>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefTable {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub name: String,
    /// First lines of the table's text.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<BriefColumn>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefColumn {
    pub name: String,
    pub summary: String,
    /// value → label (for the grid's hover).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefTerm {
    pub id: String,
    pub name: String,
    pub definition: String,
}

/// First two lines, at most 160 characters.
pub fn first_lines(s: &str) -> String {
    let lines: Vec<&str> = s
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(2)
        .collect();
    let joined = lines.join("\n");
    if joined.chars().count() > 160 {
        let mut t: String = joined.chars().take(159).collect();
        t.push('…');
        t
    } else {
        joined
    }
}

pub fn brief_of(n: &DbNotes) -> Brief {
    Brief {
        tables: n
            .tables
            .iter()
            .map(|t| BriefTable {
                schema: t.schema.clone(),
                name: t.name.clone(),
                text: first_lines(&t.text),
                columns: t
                    .columns
                    .iter()
                    .map(|c| BriefColumn {
                        name: c.name.clone(),
                        summary: c.summary(),
                        values: c
                            .values
                            .iter()
                            .map(|v| (v.value.clone(), v.label.clone()))
                            .collect(),
                    })
                    .collect(),
            })
            .collect(),
        terms: n
            .terms
            .iter()
            .map(|t| BriefTerm {
                id: t.id.clone(),
                name: t.name.clone(),
                definition: t.definition.clone(),
            })
            .collect(),
    }
}

#[tauri::command]
pub async fn notes_brief(app: AppHandle, conn_id: String, database: String) -> DbResult<Brief> {
    let notes = store(&app);
    let all = notes.try_connection(&conn_id)?;
    report_damaged(&app, &notes);
    Ok(brief_of(&all.get(&database).cloned().unwrap_or_default()))
}

/// One table's line on the overview.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OverviewTable {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub name: String,
    pub kind: TargetKind,
    pub has_text: bool,
    /// Columns with notes.
    pub noted_columns: usize,
    /// Columns known from the collected facts (0 = not collected).
    pub columns: usize,
    /// Columns that look like enums and have no values written yet.
    pub enum_hints: usize,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Overview {
    pub tables: Vec<OverviewTable>,
    pub terms: Vec<Term>,
    pub examples: Vec<Example>,
    pub proposals: Vec<ProposalView>,
    /// When facts were last collected (0 = never).
    pub facts_at: i64,
    pub facts_tables: usize,
    pub elapsed_ms: f64,
}

/// The overview of one database: every table with notes or facts, terms, examples and the
/// waiting proposals. Coverage against the full table list is worked out in the window,
/// which has that list already.
pub fn overview_in(notes: &Notes, conn_id: &str, database: &str) -> Overview {
    let started = std::time::Instant::now();
    let n = notes.get(conn_id, database);
    let f = notes.facts(conn_id, database);
    let mut tables: Vec<OverviewTable> = Vec::with_capacity(n.tables.len().max(f.tables.len()));
    let mut index: HashMap<(Option<String>, String), usize> = HashMap::new();
    for t in &n.tables {
        index.insert((t.schema.clone(), t.name.clone()), tables.len());
        tables.push(OverviewTable {
            schema: t.schema.clone(),
            name: t.name.clone(),
            kind: t.kind,
            has_text: !t.text.is_empty(),
            noted_columns: t.columns.iter().filter(|c| !c.is_empty()).count(),
            columns: 0,
            enum_hints: 0,
            text: first_lines(&t.text),
        });
    }
    for ft in &f.tables {
        let i = match index.get(&(ft.schema.clone(), ft.name.clone())) {
            Some(i) => *i,
            None => {
                tables.push(OverviewTable {
                    schema: ft.schema.clone(),
                    name: ft.name.clone(),
                    kind: ft.kind,
                    has_text: false,
                    noted_columns: 0,
                    columns: 0,
                    enum_hints: 0,
                    text: String::new(),
                });
                tables.len() - 1
            }
        };
        let note = n.table(ft.schema.as_deref(), &ft.name);
        tables[i].columns = ft.columns.len();
        tables[i].enum_hints = ft
            .columns
            .iter()
            .filter(|c| {
                // Enum-like, and some common value has no meaning written yet.
                let written = note.and_then(|t| t.column(&c.name));
                c.enum_like
                    && c.top.iter().any(|t| {
                        written.is_none_or(|x| !x.values.iter().any(|v| v.value == t.value))
                    })
            })
            .count();
    }
    tables.sort_by(|a, b| {
        (a.schema.as_deref(), a.name.as_str()).cmp(&(b.schema.as_deref(), b.name.as_str()))
    });
    let proposals = proposals_in(notes, Some(conn_id), Some(database));
    Overview {
        tables,
        terms: n.terms.clone(),
        examples: n.examples.clone(),
        proposals,
        facts_at: f.collected_at,
        facts_tables: f.tables.len(),
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    }
}

#[tauri::command]
pub async fn notes_overview(
    app: AppHandle,
    conn_id: String,
    database: String,
) -> DbResult<Overview> {
    let notes = store(&app);
    let n2 = notes.clone();
    let r = crate::i18n::spawn_blocking(move || {
        n2.try_connection(&conn_id)?;
        Ok::<_, DbError>(overview_in(&n2, &conn_id, &database))
    })
    .await
    .map_err(|e| DbError::internal(e.to_string()))?;
    report_damaged(&app, &notes);
    r
}

/// Whether a connection has notes (asked when deleting it, exporting it).
#[tauri::command]
pub async fn notes_has(app: AppHandle, conn_id: String) -> DbResult<bool> {
    Ok(store(&app).has_notes(&conn_id))
}

// ---- Editing ------------------------------------------------------------------------------

/// Replaces a table's note (its text and every column note).
pub fn save_table_in(
    notes: &Notes,
    conn_id: &str,
    database: &str,
    mut note: TableNote,
) -> DbResult<TableNote> {
    let (_, db) = notes.update(conn_id, database, |n, now| {
        note.updated_at = now;
        for c in &mut note.columns {
            if c.updated_at == 0 {
                c.updated_at = now;
            }
        }
        let schema = note.schema.clone();
        let name = note.name.clone();
        n.tables.retain(|t| !(t.schema == schema && t.name == name));
        n.tables.push(note.clone());
        Ok(())
    })?;
    Ok(db
        .table(note.schema.as_deref(), &note.name)
        .cloned()
        .unwrap_or(note))
}

#[tauri::command]
pub async fn notes_save_table(
    app: AppHandle,
    conn_id: String,
    database: String,
    note: TableNote,
) -> DbResult<TableNote> {
    let (c, d) = (conn_id.clone(), database.clone());
    let r = blocking(&app, move |n| save_table_in(n, &c, &d, note)).await?;
    changed(&app, &conn_id, &database);
    Ok(r)
}

/// Sets one column's note (the enum hint fills values this way).
pub fn save_column_in(
    notes: &Notes,
    conn_id: &str,
    database: &str,
    schema: Option<&str>,
    table: &str,
    kind: TargetKind,
    column: ColumnNote,
) -> DbResult<()> {
    notes.update(conn_id, database, |n, now| {
        let t = n.table_mut(schema, table, kind);
        t.updated_at = now;
        t.columns.retain(|c| c.name != column.name);
        t.columns.push(ColumnNote {
            updated_at: now,
            ..column
        });
        Ok(())
    })?;
    Ok(())
}

#[tauri::command]
pub async fn notes_save_column(
    app: AppHandle,
    conn_id: String,
    database: String,
    schema: Option<String>,
    table: String,
    kind: Option<TargetKind>,
    column: ColumnNote,
) -> DbResult<()> {
    let (c, d) = (conn_id.clone(), database.clone());
    blocking(&app, move |n| {
        save_column_in(
            n,
            &c,
            &d,
            schema.as_deref(),
            &table,
            kind.unwrap_or_default(),
            column,
        )
    })
    .await?;
    changed(&app, &conn_id, &database);
    Ok(())
}

pub fn save_term_in(
    notes: &Notes,
    conn_id: &str,
    database: &str,
    mut term: Term,
) -> DbResult<Term> {
    let (id, db) = notes.update(conn_id, database, |n, now| {
        term.updated_at = now;
        if term.name.trim().is_empty() {
            return Err(DbError::config(trs!(COMMANDS_TERM_NEEDS_NAME)));
        }
        if n.terms
            .iter()
            .any(|t| t.name == term.name.trim() && t.id != term.id)
        {
            return Err(DbError::config(tr!(
                COMMANDS_TERM_NAME_ALREADY_EXISTS,
                name = term.name.trim()
            )));
        }
        if term.id.is_empty() {
            term.id = crate::notes::model::new_id("t");
        }
        n.terms.retain(|t| t.id != term.id);
        n.terms.push(term.clone());
        Ok(term.id.clone())
    })?;
    Ok(db.terms.into_iter().find(|t| t.id == id).unwrap_or(term))
}

#[tauri::command]
pub async fn notes_save_term(
    app: AppHandle,
    conn_id: String,
    database: String,
    term: Term,
) -> DbResult<Term> {
    let (c, d) = (conn_id.clone(), database.clone());
    let r = blocking(&app, move |n| save_term_in(n, &c, &d, term)).await?;
    changed(&app, &conn_id, &database);
    Ok(r)
}

#[tauri::command]
pub async fn notes_delete_term(
    app: AppHandle,
    conn_id: String,
    database: String,
    id: String,
) -> DbResult<()> {
    let (c, d) = (conn_id.clone(), database.clone());
    blocking(&app, move |s| {
        s.update(&c, &d, |n, _| {
            n.terms.retain(|t| t.id != id);
            Ok(())
        })
    })
    .await?;
    changed(&app, &conn_id, &database);
    Ok(())
}

pub fn save_example_in(
    notes: &Notes,
    conn_id: &str,
    database: &str,
    mut ex: Example,
) -> DbResult<Example> {
    let (id, db) = notes.update(conn_id, database, |n, now| {
        ex.updated_at = now;
        if ex.sql.trim().is_empty() {
            return Err(DbError::config(trs!(COMMANDS_EXAMPLE_QUERY_EMPTY)));
        }
        // One example per favorite.
        if let Some(f) = &ex.favorite_id {
            if let Some(old) = n
                .examples
                .iter()
                .find(|e| e.favorite_id.as_ref() == Some(f))
            {
                ex.id = old.id.clone();
            }
        }
        if ex.id.is_empty() {
            ex.id = crate::notes::model::new_id("e");
        }
        n.examples.retain(|e| e.id != ex.id);
        n.examples.push(ex.clone());
        Ok(ex.id.clone())
    })?;
    Ok(db.examples.into_iter().find(|e| e.id == id).unwrap_or(ex))
}

#[tauri::command]
pub async fn notes_save_example(
    app: AppHandle,
    conn_id: String,
    database: String,
    example: Example,
) -> DbResult<Example> {
    let (c, d) = (conn_id.clone(), database.clone());
    let r = blocking(&app, move |n| save_example_in(n, &c, &d, example)).await?;
    changed(&app, &conn_id, &database);
    Ok(r)
}

#[tauri::command]
pub async fn notes_delete_example(
    app: AppHandle,
    conn_id: String,
    database: String,
    id: String,
) -> DbResult<()> {
    let (c, d) = (conn_id.clone(), database.clone());
    blocking(&app, move |s| {
        s.update(&c, &d, |n, _| {
            n.examples
                .retain(|e| e.id != id && e.favorite_id.as_deref() != Some(id.as_str()));
            Ok(())
        })
    })
    .await?;
    changed(&app, &conn_id, &database);
    Ok(())
}

/// Where a favorite is used as an example: (connection, database, example).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExampleUse {
    pub conn_id: String,
    pub database: String,
    pub example: Example,
}

#[tauri::command]
pub async fn notes_favorite_examples(
    app: AppHandle,
    state: State<'_, AppState>,
) -> DbResult<Vec<ExampleUse>> {
    let notes = store(&app);
    let mut out = Vec::new();
    for cfg in state.store.list().await {
        for (db, n) in notes.connection(&cfg.id).iter() {
            for e in n.examples.iter().filter(|e| e.favorite_id.is_some()) {
                out.push(ExampleUse {
                    conn_id: cfg.id.clone(),
                    database: db.clone(),
                    example: e.clone(),
                });
            }
        }
    }
    Ok(out)
}

/// One sensitive mark that covers a column, as the owner sees it before unmarking.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkView {
    /// Where it applies, in words (`所有库的 users.email`).
    pub label: String,
    /// Exactly this database / schema and this column: unmarking here removes just it.
    pub exact: bool,
}

/// The marks that make a column (field) sensitive, with whether each is exactly this place.
pub fn covering_marks(
    kind: DbKind,
    marks: &[Sensitive],
    database: &str,
    schema: Option<&str>,
    table: &str,
    column: &str,
) -> Vec<(usize, MarkView)> {
    let here_db = Some(database.to_owned()).filter(|d| !d.is_empty() && kind != DbKind::Sqlite);
    let mut out = Vec::new();
    for (i, m) in marks.iter().enumerate() {
        let one = SensitiveSet::new(std::slice::from_ref(m));
        let hit = match kind {
            DbKind::Mongodb => {
                facts::mongo_path_sensitive(column, &one.fields(Some(database), table))
            }
            DbKind::Redis => false,
            _ => one.column(Some(database), schema, table, column),
        };
        if !hit {
            continue;
        }
        let same = |a: &Option<String>, b: Option<&str>| {
            a.as_deref().map(str::to_lowercase) == b.map(str::to_lowercase)
        };
        let exact = same(&m.database, here_db.as_deref())
            && (kind != DbKind::Postgres || same(&m.schema, schema))
            && m.name.eq_ignore_ascii_case(column)
            && m.table.eq_ignore_ascii_case(table);
        let what = format!("{}.{}", m.table, m.name);
        let place = match (&m.database, &m.schema) {
            (None, None) if kind == DbKind::Sqlite => trs!(COMMANDS_FILE).to_owned(),
            (None, None) => trs!(COMMANDS_EVERY_DATABASE_SCHEMA).to_owned(),
            (None, Some(s)) => tr!(COMMANDS_SCHEMA_S_EVERY_DATABASE, s),
            (Some(d), None) if kind == DbKind::Postgres => tr!(COMMANDS_EVERY_SCHEMA_DATABASE_D, d),
            (Some(d), None) => tr!(COMMANDS_DATABASE_D, d),
            (Some(d), Some(s)) => tr!(COMMANDS_DATABASE_D_SCHEMA_S, d, s),
        };
        let under = if kind == DbKind::Mongodb && !m.name.eq_ignore_ascii_case(column) {
            if m.name.contains('.') || column.starts_with(&format!("{}.", m.name)) {
                trs!(COMMANDS_ALL_FIELDS_UNDER)
            } else {
                trs!(COMMANDS_FIELDS_NAME_ANY_LEVEL)
            }
        } else {
            ""
        };
        out.push((
            i,
            MarkView {
                label: tr!(COMMANDS_WHAT_UNDER_PLACE, place, what, under),
                exact,
            },
        ));
    }
    out
}

#[tauri::command]
pub async fn notes_sensitive_marks(
    app: AppHandle,
    state: State<'_, AppState>,
    conn_id: String,
    database: String,
    schema: Option<String>,
    table: String,
    column: String,
) -> DbResult<Vec<MarkView>> {
    let cfg = state.store.get(&conn_id).await?;
    Ok(covering_marks(
        cfg.kind,
        &marks(&app, &conn_id),
        &database,
        schema.as_deref(),
        &table,
        &column,
    )
    .into_iter()
    .map(|(_, v)| v)
    .collect())
}

/// The marks after unmarking a column: only marks exactly for this place go, unless
/// `include_broader` (the owner saw the wider marks listed and agreed). Refuses when a wider
/// mark would keep the column sensitive and the owner did not agree.
pub fn unmark(
    kind: DbKind,
    marks: &[Sensitive],
    database: &str,
    schema: Option<&str>,
    table: &str,
    column: &str,
    include_broader: bool,
) -> DbResult<Vec<Sensitive>> {
    let covering = covering_marks(kind, marks, database, schema, table, column);
    let broader: Vec<&MarkView> = covering
        .iter()
        .filter(|(_, v)| !v.exact)
        .map(|(_, v)| v)
        .collect();
    if !broader.is_empty() && !include_broader {
        return Err(DbError::config(tr!(
            COMMANDS_COLUMN_ALSO_PROTECTED_BROADER_MARK,
            marks = broader
                .iter()
                .map(|v| v.label.as_str())
                .collect::<Vec<_>>()
                .join(trs!(COMMANDS_CLAUSE_SEP))
        ))
        .with_hint(trs!(COMMANDS_REMOVING_THEM_WOULD_LEAVE_ALL)));
    }
    let drop: Vec<usize> = covering.iter().map(|(i, _)| *i).collect();
    Ok(marks
        .iter()
        .enumerate()
        .filter(|(i, _)| !drop.contains(i))
        .map(|(_, m)| m.clone())
        .collect())
}

/// Marks or unmarks a column (field) as sensitive: the same list the agent service uses
/// (`agent/access.json`), not a copy. Marking also drops the values collected from it.
/// Unmarking removes only marks for exactly this place; wider marks only with
/// `include_broader` (the window lists them first).
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn notes_set_sensitive(
    app: AppHandle,
    conn_id: String,
    database: String,
    schema: Option<String>,
    table: String,
    column: String,
    sensitive: bool,
    include_broader: Option<bool>,
) -> DbResult<()> {
    let agent = app.state::<Arc<Agent>>().inner().clone();
    let state = app.state::<AppState>();
    let cfg = state.store.get(&conn_id).await?;
    let mut a = agent.access.get(&conn_id);
    let db = Some(database.clone()).filter(|d| !d.is_empty() && cfg.kind != DbKind::Sqlite);
    let item = Sensitive {
        database: db.clone(),
        schema: schema.clone(),
        table: table.clone(),
        name: column.clone(),
    };
    let now = !covering_marks(
        cfg.kind,
        &a.sensitive,
        &database,
        schema.as_deref(),
        &table,
        &column,
    )
    .is_empty();
    if sensitive == now {
        return Ok(());
    }
    if sensitive {
        a.sensitive.push(item);
    } else {
        a.sensitive = unmark(
            cfg.kind,
            &a.sensitive,
            &database,
            schema.as_deref(),
            &table,
            &column,
            include_broader.unwrap_or(false),
        )?;
    }
    agent.access.set(&conn_id, a)?;
    if sensitive {
        let (c, d) = (conn_id.clone(), database.clone());
        let (sc, t, col) = (schema.clone(), table.clone(), column.clone());
        blocking(&app, move |n| {
            n.forget_values(&c, Some(&d), sc.as_deref(), &t, &col)
        })
        .await?;
    }
    agent.conns.forget(Some(&conn_id)).await;
    agent.tools_changed();
    agent
        .status_changed(super::agent::host(&app).as_ref())
        .await;
    changed(&app, &conn_id, &database);
    Ok(())
}

/// Drops collected values of every column the marks cover now (after the marks changed in
/// the agent settings).
pub fn scrub_marked(notes: &Notes, conn_id: &str, marks: &[Sensitive]) -> DbResult<()> {
    if marks.is_empty() {
        return Ok(());
    }
    let set = SensitiveSet::new(marks);
    notes.scrub_facts(conn_id, None, &|db, t| facts::scrub(t, db, &set))
}

// ---- Facts --------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FactsPlan {
    /// What will run, statement by statement (MongoDB / Redis: in words).
    pub statements: Vec<String>,
    pub tables: usize,
    pub production: bool,
    /// What is never read.
    pub skipped_sensitive: usize,
    /// To start exactly this plan (production).
    pub token: String,
}

/// A table to collect, `None` = all.
pub type Only = Option<Vec<(Option<String>, String)>>;

pub(crate) async fn sensitive_for(
    kind: DbKind,
    conn: &AnyConnection,
    file: Option<&str>,
    database: &str,
    marks: &[Sensitive],
) -> DbResult<SensitiveSet> {
    if marks.is_empty() {
        return Ok(SensitiveSet::default());
    }
    let derived = match kind {
        DbKind::Sqlite => crate::agent::derive::sqlite_file(file.unwrap_or_default(), marks).await,
        DbKind::Postgres => crate::agent::derive::sql(kind, conn.relational()?.as_ref(), database, marks).await,
        // One connection reads every database: what the marks imply in theirs counts too.
        DbKind::Mysql => {
            let dbs = crate::agent::derive::marked_databases(database, marks);
            crate::agent::derive::mysql_in(conn.relational()?.as_ref(), &dbs, marks).await
        }
        _ => return Ok(SensitiveSet::new(marks)),
    }
    .map_err(|e| {
        DbError::query(tr!(
            COMMANDS_CANT_READ_COPIES_SENSITIVE_COLUMNS,
            message = e.message
        ))
    })?;
    Ok(SensitiveSet::derived(marks, &derived))
}

/// A plan's connection, its kind, whether it reaches MariaDB, the samples, the sensitive set.
type SqlPlan = (AnyConnection, DbKind, bool, Vec<facts::Planned>, SensitiveSet);

async fn sql_plan(
    state: &AppState,
    conn_id: &str,
    database: &str,
    marks: &[Sensitive],
    only: Option<&[(Option<String>, String)]>,
) -> DbResult<SqlPlan> {
    let cfg = state.store.get(conn_id).await?;
    let conn = state
        .open_dedicated(conn_id, (cfg.kind != DbKind::Sqlite).then_some(database))
        .await?;
    let r = async {
        let rel = conn.relational()?.clone();
        let model = crate::er::read::load(rel.as_ref(), cfg.kind, database, None).await?;
        let sens =
            sensitive_for(cfg.kind, &conn, cfg.file_path.as_deref(), database, marks).await?;
        let mariadb = cfg.kind == DbKind::Mysql
            && crate::agent::flavor::identify(rel.as_ref()).await == crate::agent::flavor::Flavor::Mariadb;
        Ok::<_, DbError>((
            facts::plan_sql(cfg.kind, database, &model, &sens, only),
            sens,
            mariadb,
        ))
    }
    .await;
    match r {
        Ok((planned, sens, mariadb)) => Ok((conn, cfg.kind, mariadb, planned, sens)),
        Err(e) => {
            let _ = conn.base().close().await;
            Err(e)
        }
    }
}

/// The statements of a SQL plan as the owner sees them.
fn sql_statements(kind: DbKind, mariadb: bool, planned: &[facts::Planned]) -> Vec<String> {
    let mut statements = facts::session_setup(kind, mariadb);
    if kind == DbKind::Postgres {
        statements.push(tr!(
            COMMANDS_EACH_TABLE_BEGIN_READ_ONLY,
            timeout_ms = facts::STATEMENT_TIMEOUT.as_millis()
        ));
    }
    statements.extend(planned.iter().filter_map(|p| p.sql.clone()));
    statements
}

fn mongo_names(
    colls: Vec<crate::drivers::document::CollectionInfo>,
    only: &Only,
) -> Vec<crate::drivers::document::CollectionInfo> {
    let mut v: Vec<_> = colls
        .into_iter()
        .filter(|c| matches!(c.kind, crate::drivers::document::CollectionKind::Collection))
        .filter(|c| {
            only.as_ref()
                .is_none_or(|o| o.iter().any(|(_, x)| x == &c.name))
        })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

fn redis_statement(database: &str) -> String {
    tr!(
        COMMANDS_SELECT_DATABASE_SCAN_0_COUNT,
        database,
        sample = facts::REDIS_SAMPLE
    )
}

pub async fn facts_plan_in(
    state: &AppState,
    conn_id: &str,
    database: &str,
    marks: &[Sensitive],
    only: Only,
) -> DbResult<FactsPlan> {
    let cfg = state.store.get(conn_id).await?;
    let production = cfg.environment == Environment::Prod;
    match cfg.kind {
        DbKind::Mongodb => {
            let conn = state.open_dedicated(conn_id, None).await?;
            let doc = conn.document()?.clone();
            let colls = doc.list_collections(database, false).await;
            let _ = conn.base().close().await;
            let names = mongo_names(colls?, &only);
            Ok(FactsPlan {
                statements: names
                    .iter()
                    .map(|n| facts::mongo_statement(&n.name))
                    .collect(),
                tables: names.len(),
                production,
                skipped_sensitive: SensitiveSet::new(marks).fields(Some(database), "").len(),
                token: String::new(),
            })
        }
        DbKind::Redis => Ok(FactsPlan {
            statements: vec![redis_statement(database)],
            tables: 1,
            production,
            skipped_sensitive: 0,
            token: String::new(),
        }),
        _ => {
            let (conn, kind, mariadb, planned, _) =
                sql_plan(state, conn_id, database, marks, only.as_deref()).await?;
            let _ = conn.base().close().await;
            Ok(FactsPlan {
                tables: planned.len(),
                skipped_sensitive: planned
                    .iter()
                    .map(|p| p.columns.iter().filter(|c| c.sensitive).count())
                    .sum(),
                statements: sql_statements(kind, mariadb, &planned),
                production,
                token: String::new(),
            })
        }
    }
}

fn check_expected(run: &facts::Run<'_>, statements: &[String]) -> DbResult<()> {
    match &run.expect {
        Some(e) if e.as_slice() != statements => Err(DbError::config(trs!(
            COMMANDS_STATEMENTS_RUN_DIFFER_THOSE_SEEN
        ))
        .with_hint(trs!(COMMANDS_COLLECT_AGAIN_REVIEW_NEW_STATEMENTS))),
        _ => Ok(()),
    }
}

/// Polls the stop flag while `fut` runs; on stop, `on_cancel` runs once (cancels the
/// statement on the server) and `fut` is still awaited to its end.
async fn watch_cancel<T>(
    run: &facts::Run<'_>,
    fut: impl std::future::Future<Output = T>,
    on_cancel: impl std::future::Future<Output = ()>,
) -> T {
    tokio::pin!(fut);
    tokio::pin!(on_cancel);
    let mut sent = false;
    loop {
        tokio::select! {
            r = &mut fut => return r,
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)), if !sent => {
                if run.cancelled() {
                    sent = true;
                    (&mut on_cancel).await;
                }
            }
        }
    }
}

/// Collects facts and stores them. `progress(done, total, current)`; `cancel` stops the
/// statement running on the server and keeps what was collected before it. With
/// `run.expect` (production), the plan must be what the owner confirmed. Before the facts are
/// written, the values of columns sensitive by then are dropped.
pub async fn facts_run_in(
    state: &AppState,
    notes: &Notes,
    conn_id: &str,
    database: &str,
    marks: &[Sensitive],
    only: Only,
    run: &facts::Run<'_>,
) -> DbResult<usize> {
    let cfg = state.store.get(conn_id).await?;
    let mut collected: Vec<TableFacts> = Vec::new();
    let now = now_ms();
    let mut sens_start = SensitiveSet::new(marks);
    match cfg.kind {
        DbKind::Mongodb => {
            use futures_util::TryStreamExt;
            use mongodb::bson::{doc, Document};
            let conn = state.open_dedicated(conn_id, None).await?;
            let result: DbResult<()> = async {
                let docs_conn = conn.document()?.clone();
                let client = docs_conn
                    .mongo_client()
                    .ok_or_else(|| DbError::internal(trs!(COMMANDS_NO_MONGODB_CLIENT)))?;
                let colls = mongo_names(docs_conn.list_collections(database, true).await?, &only);
                check_expected(run, &colls.iter().map(|n| facts::mongo_statement(&n.name)).collect::<Vec<_>>())?;
                let sens = SensitiveSet::new(marks);
                let total = colls.len();
                for (i, c) in colls.iter().enumerate() {
                    if run.cancelled() {
                        break;
                    }
                    (run.progress)(i, total, &c.name);
                    let fields = sens.fields(Some(database), &c.name);
                    let read = async {
                        let cursor = client
                            .database(database)
                            .collection::<Document>(&c.name)
                            .aggregate(vec![doc! {"$sample": {"size": facts::MONGO_SAMPLE}}])
                            .max_time(facts::STATEMENT_TIMEOUT)
                            .await
                            .map_err(|e| DbError::query(e.to_string()))?;
                        cursor.try_collect().await.map_err(|e| DbError::query(e.to_string()))
                    };
                    // Stopping drops the read (the connection is closed right after).
                    let docs: Option<DbResult<Vec<Document>>> = tokio::select! {
                        r = read => Some(r),
                        _ = async { while !run.cancelled() { tokio::time::sleep(std::time::Duration::from_millis(100)).await; } } => None,
                    };
                    let Some(docs) = docs else { break };
                    let mut f = match &docs {
                        Ok(d) => facts::mongo_facts(&c.name, c.count, d, &fields, now),
                        Err(_) => facts::mongo_facts(&c.name, c.count, &[], &fields, now),
                    };
                    if let Err(e) = docs {
                        f.error = Some(e.message);
                    }
                    collected.push(f);
                }
                (run.progress)(collected.len(), total, "");
                Ok(())
            }
            .await;
            let _ = conn.base().close().await;
            result?;
        }
        DbKind::Redis => {
            let db: u32 = database.parse().map_err(|_| {
                DbError::config(tr!(
                    COMMANDS_INVALID_REDIS_DATABASE_NUMBER_DATABASE,
                    database
                ))
            })?;
            check_expected(run, &[redis_statement(database)])?;
            let conn = state.open_dedicated(conn_id, None).await?;
            let result: DbResult<()> = async {
                let kv = conn.key_value()?.clone();
                let total_keys = kv
                    .databases()
                    .await
                    .ok()
                    .and_then(|d| d.into_iter().find(|x| x.index == db))
                    .map(|d| d.keys);
                let mut keys: Vec<(String, String)> = Vec::new();
                let mut cursor = "0".to_owned();
                (run.progress)(0, 1, "SCAN");
                loop {
                    if run.cancelled() {
                        break;
                    }
                    let page = kv
                        .scan(&crate::drivers::keyvalue::ScanRequest {
                            db,
                            pattern: None,
                            cursor: Some(cursor.clone()),
                            count: 500,
                        })
                        .await?;
                    for k in page.keys {
                        let name = match k.key {
                            crate::drivers::keyvalue::KvBytes::Text(s) => s,
                            crate::drivers::keyvalue::KvBytes::Binary { hex } => format!("0x{hex}"),
                        };
                        keys.push((name, k.key_type));
                    }
                    cursor = page.cursor;
                    if cursor == "0" || keys.len() >= facts::REDIS_SAMPLE {
                        break;
                    }
                }
                keys.truncate(facts::REDIS_SAMPLE);
                collected = facts::redis_facts(&keys, total_keys, now);
                (run.progress)(1, 1, "");
                Ok(())
            }
            .await;
            let _ = conn.base().close().await;
            result?;
        }
        _ => {
            let (conn, kind, mariadb, planned, sens) =
                sql_plan(state, conn_id, database, marks, only.as_deref()).await?;
            sens_start = sens;
            let result: DbResult<()> = async {
                check_expected(run, &sql_statements(kind, mariadb, &planned))?;
                let rel = conn.relational()?.clone();
                for s in facts::session_setup(kind, mariadb) {
                    if let Err(e) = rel.execute(&s, 0).await {
                        let why = e.message.lines().next().unwrap_or_default().to_owned();
                        return Err(DbError::config(tr!(NOTES_NO_STATEMENT_TIME_LIMIT, why)));
                    }
                }
                let total = planned.len();
                for (i, p) in planned.iter().enumerate() {
                    if run.cancelled() {
                        break;
                    }
                    (run.progress)(i, total, &p.name);
                    let rel2 = rel.clone();
                    let t = watch_cancel(
                        run,
                        facts::run_planned(kind, rel.as_ref(), p, now),
                        async move {
                            let _ = rel2.cancel().await;
                        },
                    )
                    .await;
                    // Stopped in the middle of this table: its sample is incomplete.
                    if run.cancelled() {
                        break;
                    }
                    collected.push(t);
                }
                (run.progress)(collected.len(), total, "");
                Ok(())
            }
            .await;
            let _ = conn.base().close().await;
            result?;
        }
    }
    let n = collected.len();
    let whole = only.is_none() && !run.cancelled();
    // The marks may have changed while collecting: drop what is sensitive by now, and what
    // the database derives from the marks (copies found at the start).
    let marks_end = run.marks_now.map(|f| f()).unwrap_or_else(|| marks.to_vec());
    let sens_end = SensitiveSet::new(&marks_end);
    let db = database.to_owned();
    let scrub = move |t: &mut TableFacts| {
        facts::scrub(t, &db, &sens_start);
        facts::scrub(t, &db, &sens_end);
    };
    notes.put_facts(
        conn_id,
        database,
        DbFacts {
            collected_at: now,
            tables: collected,
        },
        whole,
        &scrub,
    )?;
    Ok(n)
}

#[derive(Default)]
pub struct FactsJobs(Mutex<HashMap<String, Arc<AtomicBool>>>);

/// Plans shown to the owner (production), by token: what a start must match.
pub struct PendingFacts {
    conn_id: String,
    database: String,
    only: Only,
    statements: Vec<String>,
}

#[derive(Default)]
pub struct FactsPlans(Mutex<HashMap<String, PendingFacts>>);

#[tauri::command]
pub async fn notes_facts_plan(
    app: AppHandle,
    state: State<'_, AppState>,
    plans: State<'_, FactsPlans>,
    conn_id: String,
    database: String,
    only: Only,
) -> DbResult<FactsPlan> {
    let mut plan = facts_plan_in(
        &state,
        &conn_id,
        &database,
        &marks(&app, &conn_id),
        only.clone(),
    )
    .await?;
    plan.token = uuid::Uuid::new_v4().to_string();
    let mut map = plans.0.lock().unwrap();
    if map.len() > 20 {
        map.clear();
    }
    map.insert(
        plan.token.clone(),
        PendingFacts {
            conn_id,
            database,
            only,
            statements: plan.statements.clone(),
        },
    );
    Ok(plan)
}

/// Starts collecting; progress comes as `notes-facts` events. On a production connection
/// the window must have shown the plan and the owner said yes: `token` names that plan, and
/// the run refuses when its statements are not the ones shown.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn notes_facts_start(
    app: AppHandle,
    state: State<'_, AppState>,
    jobs: State<'_, FactsJobs>,
    plans: State<'_, FactsPlans>,
    conn_id: String,
    database: String,
    only: Only,
    confirmed: bool,
    token: Option<String>,
) -> DbResult<String> {
    let cfg = state.store.get(&conn_id).await?;
    let mut expect = None;
    if cfg.environment == Environment::Prod {
        let pending = token
            .as_ref()
            .and_then(|t| plans.0.lock().unwrap().remove(t));
        let Some(p) = pending.filter(|p| {
            confirmed && p.conn_id == conn_id && p.database == database && p.only == only
        }) else {
            return Err(DbError::config(trs!(
                COMMANDS_PRODUCTION_CONNECTION_REVIEW_CONFIRM_STATEMENTS
            )));
        };
        expect = Some(p.statements);
    }
    let id = uuid::Uuid::new_v4().to_string();
    let cancel = Arc::new(AtomicBool::new(false));
    jobs.0.lock().unwrap().insert(id.clone(), cancel.clone());
    let app2 = app.clone();
    let job = id.clone();
    tauri::async_runtime::spawn(async move {
        let state = app2.state::<AppState>();
        let notes = store(&app2);
        let marks_start = marks(&app2, &conn_id);
        let emit_app = app2.clone();
        let job_for = job.clone();
        let progress = move |done: usize, total: usize, current: &str| {
            let _ = emit_app.emit(
                EVENT_FACTS,
                serde_json::json!({"job": job_for, "done": done, "total": total, "current": current}),
            );
        };
        let marks_app = app2.clone();
        let marks_id = conn_id.clone();
        let marks_now = move || marks(&marks_app, &marks_id);
        let mut run = facts::Run::new(&cancel, &progress);
        run.expect = expect;
        run.marks_now = Some(&marks_now);
        let r = facts_run_in(
            &state,
            &notes,
            &conn_id,
            &database,
            &marks_start,
            only,
            &run,
        )
        .await;
        let cancelled = cancel.load(Ordering::SeqCst);
        let _ = app2.emit(
            EVENT_FACTS,
            match &r {
                Ok(n) => serde_json::json!({"job": job, "finished": true, "tables": n, "cancelled": cancelled,
                                            "connId": conn_id, "database": database}),
                Err(e) => serde_json::json!({"job": job, "finished": true, "error": e, "cancelled": cancelled,
                                            "connId": conn_id, "database": database}),
            },
        );
        changed(&app2, &conn_id, &database);
        app2.state::<FactsJobs>().0.lock().unwrap().remove(&job);
    });
    Ok(id)
}

#[tauri::command]
pub async fn notes_facts_cancel(jobs: State<'_, FactsJobs>, job: String) -> DbResult<()> {
    if let Some(c) = jobs.0.lock().unwrap().get(&job) {
        c.store(true, Ordering::SeqCst);
    }
    Ok(())
}

// ---- Markdown ------------------------------------------------------------------------------

/// Writes a database's notes as Markdown. The value meanings of sensitive columns are left
/// out unless `include_sensitive_values` (the owner ticked it, knowing they are sensitive
/// values). Returns (items written, columns whose values were left out).
pub fn export_md_in(
    notes: &Notes,
    kind: DbKind,
    marks: &[Sensitive],
    conn_id: &str,
    database: &str,
    path: &str,
    include_sensitive_values: bool,
) -> DbResult<(usize, usize)> {
    let mut n = notes
        .try_connection(conn_id)?
        .get(database)
        .cloned()
        .unwrap_or_default();
    let left_out = if include_sensitive_values {
        0
    } else {
        strip_sensitive_values(&mut n, kind, marks, database)
    };
    let text = markdown::render(database, &n);
    crate::notes::store::write_atomic(&PathBuf::from(path), text.as_bytes())?;
    Ok((n.tables.len() + n.terms.len() + n.examples.len(), left_out))
}

/// Clears the value meanings of sensitive columns (fields, key patterns) in one database's
/// notes: those meanings are written about the sensitive values themselves. Returns how
/// many columns lost theirs.
pub fn strip_sensitive_values(
    n: &mut DbNotes,
    kind: DbKind,
    marks: &[Sensitive],
    database: &str,
) -> usize {
    let set = SensitiveSet::new(marks);
    let mut left_out = 0;
    for t in &mut n.tables {
        for c in &mut t.columns {
            let sensitive = match t.kind {
                TargetKind::Collection => {
                    facts::mongo_path_sensitive(&c.name, &set.fields(Some(database), &t.name))
                }
                TargetKind::KeyPattern => redis_pattern_sensitive(&set, database, &t.name),
                TargetKind::Table => set.column(
                    (kind != DbKind::Sqlite).then_some(database),
                    t.schema.as_deref(),
                    &t.name,
                    &c.name,
                ),
            };
            if sensitive && !c.values.is_empty() {
                c.values.clear();
                left_out += 1;
            }
        }
    }
    left_out
}

/// Redis: whether a key pattern's notes are about sensitive keys (a mark matches the
/// pattern, or the pattern matches the mark).
pub fn redis_pattern_sensitive(set: &SensitiveSet, database: &str, pattern: &str) -> bool {
    let db: u32 = database.parse().unwrap_or(0);
    set.key(db, pattern.as_bytes())
        || set
            .key_patterns(db)
            .iter()
            .any(|m| crate::agent::sensitive::glob(pattern.as_bytes(), m.as_bytes()))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MdExport {
    pub items: usize,
    /// Sensitive columns whose value meanings were left out.
    pub sensitive_left_out: usize,
}

#[tauri::command]
pub async fn notes_export_md(
    app: AppHandle,
    state: State<'_, AppState>,
    conn_id: String,
    database: String,
    path: String,
    include_sensitive_values: Option<bool>,
) -> DbResult<MdExport> {
    let cfg = state.store.get(&conn_id).await?;
    let marks = marks(&app, &conn_id);
    let (items, left) = blocking(&app, move |n| {
        export_md_in(
            n,
            cfg.kind,
            &marks,
            &conn_id,
            &database,
            &path,
            include_sensitive_values.unwrap_or(false),
        )
    })
    .await?;
    Ok(MdExport {
        items,
        sensitive_left_out: left,
    })
}

#[tauri::command]
pub async fn notes_md_file_name(database: String) -> DbResult<String> {
    Ok(markdown::file_name(&database))
}

/// A Markdown file read for import, waiting for the owner's choices.
pub struct PendingImport {
    conn_id: String,
    database: String,
    theirs: DbNotes,
    summary: MergeSummary,
}

#[derive(Default)]
pub struct NotesImports(Mutex<HashMap<String, PendingImport>>);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportPreview {
    pub token: String,
    #[serde(flatten)]
    pub summary: MergeSummary,
}

pub fn import_md_preview_in(
    notes: &Notes,
    imports: &NotesImports,
    conn_id: &str,
    database: &str,
    text: &str,
) -> DbResult<ImportPreview> {
    let theirs = markdown::parse(text)?;
    let summary = merge::compare(&notes.get(conn_id, database), &theirs);
    let token = uuid::Uuid::new_v4().to_string();
    let mut map = imports.0.lock().unwrap();
    map.clear();
    map.insert(
        token.clone(),
        PendingImport {
            conn_id: conn_id.to_owned(),
            database: database.to_owned(),
            theirs,
            summary: summary.clone(),
        },
    );
    Ok(ImportPreview { token, summary })
}

/// Imports: everything without a conflict, and for conflicts the file's side where the
/// owner picked it (`take`: conflict indexes).
pub fn import_md_apply_in(
    notes: &Notes,
    imports: &NotesImports,
    token: &str,
    take: &[usize],
) -> DbResult<(String, String, usize)> {
    let p = imports
        .0
        .lock()
        .unwrap()
        .remove(token)
        .ok_or_else(|| DbError::config(trs!(COMMANDS_IMPORT_EXPIRED_CHOOSE_FILE_AGAIN)))?;
    let keys: Vec<merge::ItemKey> = p
        .summary
        .conflicts
        .iter()
        .filter(|c| take.contains(&c.index))
        .map(|c| c.key.clone())
        .collect();
    let n = p.summary.added + keys.len();
    notes.update(&p.conn_id, &p.database, |mine, _| {
        merge::merge(mine, &p.theirs, &|k| keys.contains(k));
        Ok(())
    })?;
    Ok((p.conn_id, p.database, n))
}

#[tauri::command]
pub async fn notes_import_md_preview(
    app: AppHandle,
    imports: State<'_, NotesImports>,
    conn_id: String,
    database: String,
    path: String,
) -> DbResult<ImportPreview> {
    let bytes = crate::platform::read_file(&path)?;
    let text = String::from_utf8(bytes)
        .map_err(|_| DbError::config(trs!(COMMANDS_FILE_ISNT_UTF_8_TEXT)))?;
    import_md_preview_in(&store(&app), &imports, &conn_id, &database, &text)
}

#[tauri::command]
pub async fn notes_import_md_apply(
    app: AppHandle,
    imports: State<'_, NotesImports>,
    token: String,
    take: Vec<usize>,
) -> DbResult<usize> {
    let pending = imports.0.lock().unwrap().remove(&token);
    let (conn_id, database, n) = blocking(&app, move |s| {
        let one = NotesImports::default();
        if let Some(p) = pending {
            one.0.lock().unwrap().insert(token.clone(), p);
        }
        import_md_apply_in(s, &one, &token, &take)
    })
    .await?;
    changed(&app, &conn_id, &database);
    Ok(n)
}

// ---- Database comments ---------------------------------------------------------------------

/// Fills empty notes from the database's comments; never overwrites a note. Returns how many
/// were filled.
pub async fn import_comments_in(
    state: &AppState,
    notes: &Notes,
    conn_id: &str,
    database: &str,
) -> DbResult<usize> {
    let cfg = state.store.get(conn_id).await?;
    if !matches!(cfg.kind, DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite) {
        return Err(DbError::unsupported(trs!(
            COMMANDS_ONLY_SQL_DATABASES_HAVE_COMMENTS
        )));
    }
    let conn = state
        .open_dedicated(conn_id, (cfg.kind != DbKind::Sqlite).then_some(database))
        .await?;
    let model = crate::er::read::load(conn.relational()?.as_ref(), cfg.kind, database, None).await;
    let _ = conn.base().close().await;
    let from = comments::notes_from_comments(&model?);
    let (n, _) = notes.update(conn_id, database, |mine, _| {
        Ok(merge::fill_empty(mine, &from))
    })?;
    Ok(n)
}

#[tauri::command]
pub async fn notes_import_comments(
    app: AppHandle,
    state: State<'_, AppState>,
    conn_id: String,
    database: String,
) -> DbResult<usize> {
    let n = import_comments_in(&state, &store(&app), &conn_id, &database).await?;
    changed(&app, &conn_id, &database);
    Ok(n)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentsPreview {
    pub token: String,
    #[serde(flatten)]
    pub plan: WriteBackPlan,
    pub production: bool,
    /// What to type on a production connection (the database name).
    pub confirm_name: String,
}

pub struct PendingComments {
    /// The settings the preview was made with.
    then: ConnectionConfig,
    conn_id: String,
    database: String,
    only: Only,
    allow_rebuild: bool,
    script: String,
}

#[derive(Default)]
pub struct CommentPlans(Mutex<HashMap<String, PendingComments>>);

/// MySQL: the session writes and reads `SHOW CREATE TABLE` and string literals in the
/// default way (no `ANSI_QUOTES`, no `NO_BACKSLASH_ESCAPES`).
async fn mysql_plain_session(rel: &dyn RelationalConnection) -> DbResult<()> {
    let rows = crate::transfer::dump::query(rel, "SELECT @@SESSION.sql_mode").await?;
    let mode = rows
        .first()
        .and_then(|r| r.first().cloned().flatten())
        .unwrap_or_default();
    if let Some(clean) = crate::design::mysql_create::clean_sql_mode(&mode) {
        rel.execute(
            &format!(
                "SET SESSION sql_mode = {}",
                crate::transfer::sqlgen::string_literal(DbKind::Mysql, &clean)
            ),
            0,
        )
        .await?;
    }
    let _ = rel
        .execute("SET SESSION sql_quote_show_create = 1", 0)
        .await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn plan_comments(
    notes: &Notes,
    conn: &AnyConnection,
    cfg: &ConnectionConfig,
    database: &str,
    marks: &[Sensitive],
    only: Option<&[(Option<String>, String)]>,
    allow_rebuild: bool,
) -> DbResult<WriteBackPlan> {
    let rel = conn.relational()?.clone();
    let kind = cfg.kind;
    if kind == DbKind::Mysql {
        mysql_plain_session(rel.as_ref()).await?;
    }
    let sens = sensitive_for(kind, conn, cfg.file_path.as_deref(), database, marks).await?;
    let n = notes
        .try_connection(&cfg.id)?
        .get(database)
        .cloned()
        .unwrap_or_default();
    comments::plan_write_back(
        rel.as_ref(),
        kind,
        database,
        &n,
        &comments::PlanOptions {
            only,
            sens: &sens,
            allow_rebuild,
        },
    )
    .await
}

/// Previews writing the notes into the database's comments. `allow_rebuild`: the owner
/// agreed that MySQL may rebuild the tables (statements without `ALGORITHM=INSTANT`).
#[allow(clippy::too_many_arguments)]
pub async fn comments_plan_in(
    state: &AppState,
    notes: &Notes,
    plans: &CommentPlans,
    marks: &[Sensitive],
    conn_id: &str,
    database: &str,
    only: Only,
    allow_rebuild: bool,
) -> DbResult<CommentsPreview> {
    let saved = state.saved(conn_id).await?;
    let cfg = &saved.0;
    let conn = state.open_saved(&saved, Some(database)).await?;
    let plan = plan_comments(
        notes,
        &conn,
        cfg,
        database,
        marks,
        only.as_deref(),
        allow_rebuild,
    )
    .await;
    let _ = conn.base().close().await;
    let plan = plan?;
    let token = uuid::Uuid::new_v4().to_string();
    plans.0.lock().unwrap().insert(
        token.clone(),
        PendingComments {
            then: cfg.clone(),
            conn_id: conn_id.to_owned(),
            database: database.to_owned(),
            only,
            allow_rebuild,
            script: plan.script(),
        },
    );
    Ok(CommentsPreview {
        token,
        plan,
        production: cfg.environment == Environment::Prod,
        confirm_name: database.to_owned(),
    })
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentsResult {
    /// Tables whose statements all ran.
    pub done: Vec<String>,
    pub failed: Option<String>,
    pub error: Option<DbError>,
    /// The failed table's statements that ran before the failure (MySQL: they took
    /// effect, the table was changed only in part).
    pub partial: Vec<String>,
    /// Tables not reached after the failure.
    pub not_run: Vec<String>,
    /// MySQL refused `ALGORITHM=INSTANT` / `INPLACE` for these tables: written only if the
    /// owner agrees to a rebuild (preview again with `allow_rebuild`).
    pub needs_rebuild: Vec<(Option<String>, String)>,
    /// MySQL: columns whose definition is not the same after running (apart from the
    /// comment). Should never happen; said when it does.
    pub definition_changed: Vec<String>,
}

/// Runs a previewed write-back. The plan is made again and must match what was shown;
/// production connections need the database name typed.
pub async fn comments_apply_in(
    state: &AppState,
    notes: &Notes,
    plans: &CommentPlans,
    marks: &[Sensitive],
    token: &str,
    typed_name: Option<&str>,
) -> DbResult<CommentsResult> {
    let pending = plans
        .0
        .lock()
        .unwrap()
        .remove(token)
        .ok_or_else(|| DbError::config(trs!(COMMANDS_PREVIEW_EXPIRED_PREVIEW_AGAIN)))?;
    // One reading, which still leads where the preview was made.
    let saved = state.saved_like(&pending.then).await.map_err(|e| match crate::backup::before::is_changed(&e) {
        true => DbError::config(trs!(COMMANDS_PREVIEW_CONNECTION_CHANGED)).with_code("CONNECTION_CHANGED"),
        false => e,
    })?;
    let cfg = &saved.0;
    if cfg.environment == Environment::Prod && typed_name != Some(pending.database.as_str()) {
        return Err(DbError::config(trs!(
            COMMANDS_PRODUCTION_CONNECTION_TYPE_DATABASE_NAME
        )));
    }
    let conn = state.open_saved(&saved, Some(&pending.database)).await?;
    let rel = conn.relational()?.clone();
    let result = async {
        let plan = plan_comments(
            notes,
            &conn,
            cfg,
            &pending.database,
            marks,
            pending.only.as_deref(),
            pending.allow_rebuild,
        )
        .await?;
        if plan.script() != pending.script {
            return Err(
                DbError::config(trs!(COMMANDS_NOTES_SENSITIVE_MARKS_TABLE_STRUCTURE))
                    .with_hint(trs!(COMMANDS_PREVIEW_AGAIN_THEN_CONFIRM_RUN)),
            );
        }
        super::design::limit_lock_wait(rel.as_ref(), cfg.kind).await;
        let record = |sql: &str, ms: f64, err: Option<&DbError>| {
            state.history.record(NewEntry {
                conn_id: cfg.id.clone(),
                conn_name: cfg.name.clone(),
                kind: cfg.kind,
                database: Some(pending.database.clone()),
                statement: sql.to_owned(),
                executed_at: crate::store::history::now_ms(),
                elapsed_ms: ms,
                rows: None,
                has_more: false,
                affected: None,
                error: err.map(|e| e.message.clone()),
            });
        };
        let mut out = CommentsResult::default();
        for t in &plan.tables {
            let name = match &t.schema {
                Some(s) => format!("{s}.{}", t.table),
                None => t.table.clone(),
            };
            if out.failed.is_some() {
                out.not_run.push(name);
                continue;
            }
            if let Some(p) = &t.plan {
                // PostgreSQL: one transaction, all or nothing.
                let o = crate::design::apply::apply(
                    rel.as_ref(),
                    cfg.kind,
                    &t.table_ref,
                    &t.table,
                    p,
                    &record,
                )
                .await;
                if o.ok {
                    out.done.push(name);
                } else {
                    out.failed = Some(name);
                    out.error = o.error.map(super::design::apply_hint);
                }
                continue;
            }
            // MySQL: statement by statement (each commits).
            let mut ran = Vec::new();
            let mut failed = None;
            for sql in &t.statements {
                let started = std::time::Instant::now();
                let r = rel.execute(sql, 0).await.map(|_| ());
                record(
                    sql,
                    started.elapsed().as_secs_f64() * 1000.0,
                    r.as_ref().err(),
                );
                match r {
                    Ok(()) => ran.push(sql.clone()),
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                }
            }
            if !t.before.is_empty() && !ran.is_empty() {
                out.definition_changed
                    .extend(comments::mysql_changed_definitions(rel.as_ref(), t).await);
            }
            settle_mysql_table(&mut out, name, t, ran, failed);
        }
        Ok(out)
    }
    .await;
    let _ = conn.base().close().await;
    state.forget_table_metas(&pending.conn_id);
    result
}

/// Records how a MySQL table's statements went: done; refused for its algorithm (never
/// retried without it — the owner decides about a rebuild); or failed, with the statements
/// that had already taken effect.
pub fn settle_mysql_table(
    out: &mut CommentsResult,
    name: String,
    t: &comments::TablePlan,
    ran: Vec<String>,
    failed: Option<DbError>,
) {
    match failed {
        None => out.done.push(name),
        Some(e) if crate::design::apply::algorithm_refused(&e) && !t.may_rebuild => {
            out.needs_rebuild.push((t.schema.clone(), t.table.clone()));
            if !ran.is_empty() {
                out.partial.extend(ran);
                out.failed = Some(name);
                out.error = Some(
                    DbError::config(tr!(COMMANDS_TABLE_WAS_ONLY_PARTLY_CHANGED, table = t.table))
                        .with_hint(trs!(COMMANDS_CONTINUE_ALLOW_REBUILDING_TABLE_THEN)),
                );
            }
        }
        Some(e) => {
            out.partial.extend(ran);
            out.failed = Some(name);
            out.error = Some(super::design::apply_hint(e));
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn notes_comments_plan(
    app: AppHandle,
    state: State<'_, AppState>,
    plans: State<'_, CommentPlans>,
    conn_id: String,
    database: String,
    only: Only,
    allow_rebuild: Option<bool>,
) -> DbResult<CommentsPreview> {
    let marks = marks(&app, &conn_id);
    comments_plan_in(
        &state,
        &store(&app),
        &plans,
        &marks,
        &conn_id,
        &database,
        only,
        allow_rebuild.unwrap_or(false),
    )
    .await
}

#[tauri::command]
pub async fn notes_comments_apply(
    app: AppHandle,
    state: State<'_, AppState>,
    plans: State<'_, CommentPlans>,
    token: String,
    typed_name: Option<String>,
) -> DbResult<CommentsResult> {
    let conn_id = plans
        .0
        .lock()
        .unwrap()
        .get(&token)
        .map(|p| p.conn_id.clone())
        .unwrap_or_default();
    let marks = marks(&app, &conn_id);
    comments_apply_in(
        &state,
        &store(&app),
        &plans,
        &marks,
        &token,
        typed_name.as_deref(),
    )
    .await
}

#[tauri::command]
pub async fn notes_comments_cancel(plans: State<'_, CommentPlans>, token: String) -> DbResult<()> {
    plans.0.lock().unwrap().remove(&token);
    Ok(())
}

// ---- Proposals ------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposalView {
    #[serde(flatten)]
    pub proposal: Proposal,
    pub label: String,
    /// What is there now, in the same shape.
    pub current: Fields,
}

pub fn proposals_in(
    notes: &Notes,
    conn_id: Option<&str>,
    database: Option<&str>,
) -> Vec<ProposalView> {
    let mut cache: HashMap<(String, String), DbNotes> = HashMap::new();
    notes
        .proposals()
        .into_iter()
        .filter(|p| {
            conn_id.is_none_or(|c| c == p.conn_id) && database.is_none_or(|d| d == p.database)
        })
        .map(|p| {
            let n = cache
                .entry((p.conn_id.clone(), p.database.clone()))
                .or_insert_with(|| notes.get(&p.conn_id, &p.database));
            ProposalView {
                label: p.target.label(),
                current: proposals::current(n, &p.target),
                proposal: p,
            }
        })
        .collect()
}

#[tauri::command]
pub async fn notes_proposals(
    app: AppHandle,
    conn_id: Option<String>,
    database: Option<String>,
) -> DbResult<Vec<ProposalView>> {
    Ok(proposals_in(
        &store(&app),
        conn_id.as_deref(),
        database.as_deref(),
    ))
}

/// Accepts proposals; `edited` replaces the fields of a single one (改后接受).
pub fn accept_in(
    notes: &Notes,
    ids: &[String],
    edited: Option<Fields>,
) -> DbResult<Vec<(String, String)>> {
    let taken = notes.take_proposals(ids)?;
    let mut by_db: HashMap<(String, String), Vec<Proposal>> = HashMap::new();
    for p in &taken {
        by_db
            .entry((p.conn_id.clone(), p.database.clone()))
            .or_default()
            .push(p.clone());
    }
    let mut touched = Vec::new();
    for ((conn, db), list) in by_db {
        let r = notes.update(&conn, &db, |n, now| {
            for p in &list {
                let fields = match (&edited, ids.len()) {
                    (Some(f), 1) => f,
                    _ => &p.fields,
                };
                proposals::apply(n, &p.target, fields, now)?;
            }
            Ok(())
        });
        if let Err(e) = r {
            let _ = notes.put_back(list);
            return Err(e);
        }
        touched.push((conn, db));
    }
    Ok(touched)
}

#[tauri::command]
pub async fn notes_proposal_accept(
    app: AppHandle,
    ids: Vec<String>,
    edited: Option<Fields>,
) -> DbResult<()> {
    for (c, d) in blocking(&app, move |s| accept_in(s, &ids, edited)).await? {
        changed(&app, &c, &d);
    }
    let _ = app.emit(EVENT_PROPOSALS, serde_json::json!({}));
    Ok(())
}

#[tauri::command]
pub async fn notes_proposal_reject(app: AppHandle, ids: Vec<String>) -> DbResult<()> {
    blocking(&app, move |s| s.take_proposals(&ids)).await?;
    let _ = app.emit(EVENT_PROPOSALS, serde_json::json!({}));
    Ok(())
}

/// Number of proposals waiting (status bar).
#[tauri::command]
pub async fn notes_proposal_count(app: AppHandle) -> DbResult<usize> {
    Ok(store(&app).proposals().len())
}
