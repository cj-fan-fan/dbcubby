//! One backup out as plain, unencrypted files the existing tools read back (1.12.0):
//! SQL databases → one `.sql` ([`super::script`]: structure, INSERTs, then foreign keys); MongoDB → one `.jsonl` per
//! collection (Canonical Extended JSON, what Import reads); Redis → one file per database
//! in the Redis export format (header line + one key per line).

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use mongodb::bson::{Bson, Document, RawDocumentBuf};
use serde::Serialize;

use super::format::Rec;
use super::model::Entry;
use super::Backups;
use crate::drivers::DbKind;
use crate::error::{DbError, DbResult};
use crate::platform::names::Distinct;
use crate::sql_comment::{block, inline};
use crate::transfer::sqlgen::{quote, table_name};

/// Rows per INSERT in the `.sql` file.
const INSERT_ROWS: usize = 100;

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Exported {
    pub files: Vec<String>,
    pub tables: usize,
    pub rows: u64,
    /// SQL: what to do before loading the file, and what it leaves out.
    pub notes: Vec<String>,
}

fn io(p: &Path) -> impl Fn(std::io::Error) -> DbError + '_ {
    move |e| DbError::query(tr!(BACKUP_EXPORT_WRITE, path = p.display().to_string(), message = e.to_string()))
}

/// A new file next to the final one; renamed into place when complete.
struct Out {
    tmp: PathBuf,
    path: PathBuf,
    w: BufWriter<File>,
}

impl Out {
    fn create(path: &Path) -> DbResult<Out> {
        let tmp = path.with_file_name(format!(
            ".{}.{}.part",
            path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            uuid::Uuid::new_v4().simple()
        ));
        let f = crate::platform::create_private(&tmp).map_err(io(&tmp))?;
        Ok(Out { tmp, path: path.to_owned(), w: BufWriter::with_capacity(256 * 1024, f) })
    }

    fn line(&mut self, s: &str) -> DbResult<()> {
        let tmp = self.tmp.clone();
        self.w.write_all(s.as_bytes()).map_err(io(&tmp))?;
        self.w.write_all(b"\n").map_err(io(&tmp))
    }

    fn finish(mut self) -> DbResult<String> {
        // On error, Drop removes the part file.
        let tmp = self.tmp.clone();
        self.w.flush().map_err(io(&tmp))?;
        self.w.get_ref().sync_all().map_err(io(&tmp))?;
        crate::platform::replace_file(&tmp, &self.path).map_err(io(&self.path))?;
        Ok(self.path.display().to_string())
    }
}

impl Drop for Out {
    fn drop(&mut self) {
        // Not finished (error or cancel): no half file left behind.
        let _ = std::fs::remove_file(&self.tmp);
    }
}

/// `orders.jsonl` + `shop.orders` → `orders.shop.orders.jsonl` (one file per part; ` (2)` when
/// two parts would be the same file).
fn part_path(base: &Path, part: &str, names: &mut Distinct) -> PathBuf {
    let safe: String = part
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .take(120)
        .collect();
    let stem = base.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "backup".into());
    let ext = base.extension().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "jsonl".into());
    base.with_file_name(names.name(&format!("{stem}.{safe}"), &format!(".{ext}")))
}

fn cancelled(cancel: &AtomicBool) -> DbResult<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(DbError::query(trs!(BACKUP_CANCELLED)).with_code("BACKUP_CANCELLED"));
    }
    Ok(())
}

pub fn export(b: &Backups, e: &Entry, path: &Path, cancel: &AtomicBool) -> DbResult<Exported> {
    match e.kind {
        DbKind::Postgres | DbKind::Mysql | DbKind::Sqlite => sql(b, e, path, cancel),
        DbKind::Mongodb => mongo(b, e, path, cancel),
        DbKind::Redis => redis(b, e, path, cancel),
    }
}

fn sql(b: &Backups, e: &Entry, path: &Path, cancel: &AtomicBool) -> DbResult<Exported> {
    let kind = e.kind;
    // The tables first (the whole file is read twice): what depends on what decides the order.
    let mut recs = Vec::new();
    let mut r = b.store.open(e)?;
    while let Some(rec) = r.next()? {
        cancelled(cancel)?;
        if let Rec::Table(t) = rec {
            recs.push(*t);
        }
    }
    let parts = super::script::script(kind, &recs);
    let mut r = b.store.open(e)?;
    let mut out = Out::create(path)?;
    let mut done = Exported { notes: parts.notes, ..Default::default() };
    out.line(&block(&format!("DBCubby backup of {} ({}), not encrypted", inline(&e.conn_name), kind.display_name())))?;
    for l in &parts.head {
        out.line(l)?;
    }
    let mut creates = parts.tables.into_iter();
    let mut head = String::new();
    let mut columns: Vec<super::format::ColDef> = Vec::new();
    while let Some(rec) = r.next()? {
        cancelled(cancel)?;
        match rec {
            Rec::Table(t) => {
                done.tables += 1;
                let name = match kind {
                    DbKind::Postgres => table_name(kind, Some(t.schema.as_deref().unwrap_or("public")), &t.name),
                    _ => quote(kind, &t.name),
                };
                out.line("")?;
                if t.partial.is_some() {
                    out.line("-- Only the rows that were about to change.")?;
                }
                for l in creates.next().unwrap_or_default() {
                    out.line(&l)?;
                }
                // Generated columns are not in the backup (computed again on insert).
                let cols: Vec<String> = t.columns.iter().map(|c| quote(kind, &c.name)).collect();
                let overriding = kind == DbKind::Postgres && t.columns.iter().any(|c| c.identity_always);
                columns = t.columns.clone();
                head = format!(
                    "INSERT INTO {name} ({}){} VALUES",
                    cols.join(", "),
                    if overriding { " OVERRIDING SYSTEM VALUE" } else { "" }
                );
            }
            Rec::Rows(rows) => {
                for chunk in rows.chunks(INSERT_ROWS) {
                    let values: Vec<String> = chunk
                        .iter()
                        .map(|row| {
                            let v: Vec<String> = row
                                .iter()
                                .cloned()
                                .enumerate()
                                .map(|(i, v)| super::restore::value_sql(kind, columns.get(i), v))
                                .collect();
                            format!("({})", v.join(", "))
                        })
                        .collect();
                    out.line(&format!("{head}\n  {};", values.join(",\n  ")))?;
                    done.rows += chunk.len() as u64;
                }
            }
            _ => {}
        }
    }
    for l in &parts.tail {
        out.line(l)?;
    }
    done.files.push(out.finish()?);
    Ok(done)
}

fn mongo(b: &Backups, e: &Entry, path: &Path, cancel: &AtomicBool) -> DbResult<Exported> {
    let many = e.tables.len() > 1;
    let mut r = b.store.open(e)?;
    let mut done = Exported::default();
    let mut cur: Option<Out> = None;
    let mut names = Distinct::default();
    while let Some(rec) = r.next()? {
        cancelled(cancel)?;
        match rec {
            Rec::Coll(c) => {
                if let Some(o) = cur.take() {
                    done.files.push(o.finish()?);
                }
                done.tables += 1;
                let p = if many { part_path(path, &format!("{}.{}", c.database, c.name), &mut names) } else { path.to_owned() };
                cur = Some(Out::create(&p)?);
            }
            Rec::Docs(bytes) => {
                let Some(o) = cur.as_mut() else { continue };
                for d in super::format::split_docs(&bytes)? {
                    let raw = RawDocumentBuf::from_bytes(d.to_vec()).map_err(|e| DbError::query(tr!(BACKUP_RECORD_BAD, detail = e.to_string())))?;
                    let doc: Document = raw.to_document().map_err(|e| DbError::query(tr!(BACKUP_RECORD_BAD, detail = e.to_string())))?;
                    let json = Bson::Document(doc).into_canonical_extjson();
                    o.line(&serde_json::to_string(&json).map_err(|e| DbError::internal(e.to_string()))?)?;
                    done.rows += 1;
                }
            }
            _ => {}
        }
    }
    if let Some(o) = cur.take() {
        done.files.push(o.finish()?);
    }
    Ok(done)
}

fn redis(b: &Backups, e: &Entry, path: &Path, cancel: &AtomicBool) -> DbResult<Exported> {
    let many = e.tables.len() > 1;
    let mut r = b.store.open(e)?;
    let mut done = Exported::default();
    let mut files: Vec<(u32, Out)> = Vec::new();
    let mut names = Distinct::default();
    while let Some(rec) = r.next()? {
        cancelled(cancel)?;
        let Rec::Keys(k) = rec else { continue };
        if !files.iter().any(|(db, _)| *db == k.db) {
            let p = if many { part_path(path, &format!("db{}", k.db), &mut names) } else { path.to_owned() };
            let mut o = Out::create(&p)?;
            let header = crate::transfer::redis::Header {
                db_client_redis_export: crate::transfer::redis::FORMAT_VERSION,
                mode: crate::drivers::redis::dump::DumpMode::Json,
                exported_at_ms: Some(e.created_ms),
                source: Some(e.conn_name.clone()),
                db: Some(k.db),
            };
            o.line(&serde_json::to_string(&header).map_err(|e| DbError::internal(e.to_string()))?)?;
            files.push((k.db, o));
            done.tables += 1;
        }
        if let Some((_, o)) = files.iter_mut().find(|(db, _)| *db == k.db) {
            for l in &k.lines {
                o.line(l)?;
                done.rows += 1;
            }
        }
    }
    for (_, o) in files {
        done.files.push(o.finish()?);
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_parts_never_share_a_file() {
        let mut n = Distinct::default();
        let mut p = |part: &str| part_path(Path::new("/x/b.jsonl"), part, &mut n).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        assert_eq!(p("shop.orders"), "b.shop.orders.jsonl");
        assert_eq!(p("shop.Orders"), "b.shop.Orders (2).jsonl");
        assert_eq!(p("shop.a b"), "b.shop.a_b.jsonl");
        assert_eq!(p("shop.a/b"), "b.shop.a_b (2).jsonl");
        let long = "x".repeat(130);
        assert_ne!(p(&format!("{long}1")), p(&format!("{long}2")), "cut to the same 120 characters");
    }
}
