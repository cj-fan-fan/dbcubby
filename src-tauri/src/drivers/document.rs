//! Wire types of document connections (MongoDB today). Shared by the driver trait
//! ([`DocumentConnection`](super::DocumentConnection)), the Tauri commands and the UI
//! (`src/lib/types.ts`).
//!
//! Documents travel as **Extended JSON text** (relaxed, except that Int64 stays
//! `{"$numberLong": "…"}` so JavaScript never rounds it). The UI parses it for display and
//! sends edited text back unchanged, so `10.0` stays a double and `NumberLong(5)` stays an
//! Int64 after an edit.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CollectionKind {
    Collection,
    Timeseries,
    View,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionInfo {
    pub name: String,
    pub kind: CollectionKind,
    /// `estimatedDocumentCount` (collections only, when asked for).
    pub count: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FindRequest {
    pub database: String,
    pub collection: String,
    /// Filter, sort and projection documents as mongo-shell or Extended JSON text
    /// (`{age: {$gt: 30}, _id: ObjectId("…")}`); empty = none.
    #[serde(default)]
    pub filter: Option<String>,
    #[serde(default)]
    pub sort: Option<String>,
    #[serde(default)]
    pub projection: Option<String>,
    #[serde(default)]
    pub skip: u64,
    pub limit: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocPage {
    /// One Extended JSON text per document.
    pub docs: Vec<String>,
    pub has_more: bool,
    pub elapsed_ms: f64,
    /// Why these documents cannot be edited in place (a computed projection); `None`: they can.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only: Option<String>,
}

/// The collection a query result's documents come from, unchanged (they can be edited).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocSource {
    pub database: String,
    pub collection: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DocResultKind {
    /// Documents from a cursor or a list (`find`, `aggregate`, `show collections`).
    Documents,
    /// One value (`countDocuments`, `distinct`, `runCommand`): `docs[0]`.
    Value,
    /// Outcome of a write (`insertOne`, `updateMany`, …): `docs[0]`.
    Write,
    /// Nothing to show but `message` (`use db`).
    Message,
}

/// Result of one statement in a query tab.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocResult {
    pub kind: DocResultKind,
    pub docs: Vec<String>,
    /// More documents can be read with `fetch_more`.
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// `use <db>` switched the tab to this database.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    pub elapsed_ms: f64,
    /// Documents: the collection they are stored in as shown (editable), else why not
    /// (`read_only`). Only on the first page of a statement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<DocSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only: Option<String>,
    /// Where a statement of the editor ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub place: Option<crate::place::Place>,
}

impl DocResult {
    pub fn new(kind: DocResultKind, docs: Vec<String>) -> Self {
        Self {
            kind,
            docs,
            has_more: false,
            message: None,
            database: None,
            elapsed_ms: 0.0,
            source: None,
            read_only: None,
            place: None,
        }
    }

    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }
}

/// What a statement would do, so the UI can ask first.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatementCheck {
    /// e.g. `deleteMany`, `find`, `runCommand`.
    pub method: String,
    /// Changes data (or may: `runCommand` counts as writing).
    pub write: bool,
    /// Drops or changes data in bulk (`drop`, `dropDatabase`, `deleteMany({})`,
    /// `updateMany({})`): asked on production connections (or everywhere, by setting).
    pub dangerous: bool,
    /// Why it is dangerous, for the confirmation.
    pub reason: Option<String>,
    /// The collection the statement works on.
    pub collection: Option<String>,
}
