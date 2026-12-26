//! Read-only checks for MongoDB. An agent may only run `find`, `aggregate`,
//! `countDocuments`, `distinct`, `listCollections`, `listIndexes` and `collStats`, always with
//! `maxTimeMS`, and never on MongoDB's own databases ([`own_database`]). A pipeline may only use
//! the stages of [`READ_STAGES`], nested ones too; filters and pipelines must not contain
//! operators that run server-side JavaScript (`$function`, `$accumulator`, `$where`); `mapReduce`
//! is never allowed. The statement is read by the query tab's shell parser (`shell.rs`) and
//! turned into one of the operations below, which the app runs itself with the driver.

use serde_json::Value as Json;

use super::sql::Rejection;
use crate::drivers::mongodb::shell::{parse_statement, Call, Statement};

/// A read the agent may run.
#[derive(Debug, Clone, PartialEq)]
pub enum ReadOp {
    Find {
        db: Option<String>,
        collection: String,
        filter: Json,
        projection: Option<Json>,
        sort: Option<Json>,
        skip: Option<u64>,
        limit: Option<i64>,
    },
    Aggregate {
        db: Option<String>,
        collection: String,
        pipeline: Vec<Json>,
    },
    Count {
        db: Option<String>,
        collection: String,
        filter: Json,
    },
    Distinct {
        db: Option<String>,
        collection: String,
        field: String,
        filter: Json,
    },
    ListCollections {
        db: Option<String>,
    },
    ListIndexes {
        db: Option<String>,
        collection: String,
    },
    CollStats {
        db: Option<String>,
        collection: String,
    },
}

impl ReadOp {
    pub fn collection(&self) -> Option<&str> {
        match self {
            ReadOp::Find { collection, .. }
            | ReadOp::Aggregate { collection, .. }
            | ReadOp::Count { collection, .. }
            | ReadOp::Distinct { collection, .. }
            | ReadOp::ListIndexes { collection, .. }
            | ReadOp::CollStats { collection, .. } => Some(collection),
            ReadOp::ListCollections { .. } => None,
        }
    }

    pub fn db(&self) -> Option<&str> {
        match self {
            ReadOp::Find { db, .. }
            | ReadOp::Aggregate { db, .. }
            | ReadOp::Count { db, .. }
            | ReadOp::Distinct { db, .. }
            | ReadOp::ListCollections { db }
            | ReadOp::ListIndexes { db, .. }
            | ReadOp::CollStats { db, .. } => db.as_deref(),
        }
    }
}

/// Stages that write.
const WRITE_STAGES: &[&str] = &["$out", "$merge"];
/// Operators that run JavaScript on the server.
const JS_OPERATORS: &[&str] = &["$where", "$function", "$accumulator"];
/// Stages that show other sessions' queries: `$planCacheStats` gives their conditions, and a
/// value compared in `$expr` isn't hidden by its field's name. The others need
/// `aggregate: 1`, which an AI tool's aggregate never is; they are refused here all the same.
const OTHERS_QUERIES: &[&str] = &["$planCacheStats", "$currentOp", "$listSessions", "$listLocalSessions", "$queryStats", "$listSampledQueries"];
/// Stages that give what was changed elsewhere. The server refuses `$changeStream` with the
/// `$limit` put at the end of every pipeline; that isn't what keeps it out.
const CHANGES: &[&str] = &["$changeStream", "$changeStreamSplitLargeEvent"];

/// Stages an AI tool's pipeline may use, at the top and in the pipelines of `$facet`, `$lookup`
/// and `$unionWith`: the ones that read and reshape documents. Any other isn't run: one that
/// writes, shows the server's state or other sessions, waits for changes, or one a later server
/// adds.
pub const READ_STAGES: &[&str] = &[
    "$match",
    "$project",
    "$group",
    "$sort",
    "$limit",
    "$skip",
    "$unwind",
    "$lookup",
    "$addFields",
    "$set",
    "$unset",
    "$count",
    "$facet",
    "$bucket",
    "$bucketAuto",
    "$sortByCount",
    "$replaceRoot",
    "$replaceWith",
    "$sample",
    "$graphLookup",
    "$unionWith",
    "$densify",
    "$fill",
    "$setWindowFields",
    "$geoNear",
    "$redact",
    "$collStats",
    "$indexStats",
];

/// Atlas Search's stages. They read the collection's own search index, and only as the first step
/// of a pipeline or of a `$lookup` / `$unionWith` sub-pipeline (MongoDB's rule too; never in
/// `$facet`). Where the collection has sensitive fields they aren't run (`mongotools`): the index
/// may hold those fields, and highlights, facets and stored fields return their values.
pub const SEARCH_STAGES: &[&str] = &["$search", "$searchMeta", "$vectorSearch"];

/// MongoDB's own databases: other sessions' transactions and the log of every change, the
/// server's start-up settings, accounts. Never read by an AI tool. Compared in any case: a
/// database's name can't differ from another's by case alone.
pub fn own_database(db: &str) -> bool {
    crate::drivers::mongodb::SYSTEM_DATABASES.contains(&db.trim().to_ascii_lowercase().as_str())
}

/// Every stage of a pipeline, and of the pipelines in it, is on [`READ_STAGES`].
pub fn check_stages(pipeline: &[Json]) -> Result<(), Rejection> {
    stages_at(pipeline, 0, true)
}

/// Whether the pipeline starts with one of [`SEARCH_STAGES`].
pub fn searches(pipeline: &[Json]) -> Option<&str> {
    let first = pipeline.first()?.as_object().filter(|o| o.len() == 1)?.keys().next()?;
    SEARCH_STAGES.contains(&first.as_str()).then_some(first.as_str())
}

/// `search_first`: whether the pipeline may start with one of [`SEARCH_STAGES`].
fn stages_at(pipeline: &[Json], depth: usize, search_first: bool) -> Result<(), Rejection> {
    let one_field = || rej(tras!(AGENT_MCP_STAGE_ONE_FIELD));
    if depth > 32 {
        return Err(one_field());
    }
    for (i, stage) in pipeline.iter().enumerate() {
        let Some((name, body)) = stage.as_object().filter(|o| o.len() == 1).and_then(|o| o.iter().next()) else {
            return Err(one_field());
        };
        if SEARCH_STAGES.contains(&name.as_str()) {
            if i == 0 && search_first {
                continue;
            }
            return Err(Rejection { message: tra!(AGENT_MCP_SEARCH_STAGE_FIRST, stage = name), hint: Some(tras!(AGENT_MCP_SEARCH_STAGE_FIRST_HINT).to_owned()) });
        }
        if !READ_STAGES.contains(&name.as_str()) {
            return Err(Rejection {
                message: tra!(AGENT_MCP_STAGE_NOT_LISTED, stage = name),
                hint: Some(tra!(AGENT_MCP_STAGES_LISTED, stages = READ_STAGES.join(" "), search = SEARCH_STAGES.join(" "))),
            });
        }
        let (nested, search_first): (Vec<&Json>, bool) = match name.as_str() {
            "$facet" => match body {
                Json::Object(facets) => (facets.values().collect(), false),
                _ => return Err(one_field()),
            },
            "$lookup" | "$unionWith" => (body.get("pipeline").into_iter().collect(), true),
            _ => (Vec::new(), false),
        };
        for p in nested {
            let Json::Array(p) = p else {
                return Err(one_field());
            };
            stages_at(p, depth + 1, search_first)?;
        }
    }
    Ok(())
}

/// Checks every key of a filter / pipeline / projection, at any depth.
pub fn check_value(v: &Json) -> Result<(), Rejection> {
    match v {
        Json::Object(map) => {
            for (k, val) in map {
                if WRITE_STAGES.contains(&k.as_str()) {
                    return Err(rej(tra!(AGENT_MCP_READ_ONLY_QUERIES_CANT_USE, k)));
                }
                if JS_OPERATORS.contains(&k.as_str()) {
                    return Err(rej(tra!(AGENT_MCP_K_ISNT_ALLOWED_RUNS_JAVASCRIPT, k)));
                }
                if OTHERS_QUERIES.contains(&k.as_str()) {
                    return Err(rej(tra!(AGENT_MCP_STAGE_SHOWS_OTHERS_QUERIES, k)));
                }
                if CHANGES.contains(&k.as_str()) {
                    return Err(rej(tra!(AGENT_MCP_STAGE_SHOWS_CHANGES, k)));
                }
                check_value(val)?;
            }
            Ok(())
        }
        Json::Array(items) => items.iter().try_for_each(check_value),
        _ => Ok(()),
    }
}

fn rej(m: impl Into<String>) -> Rejection {
    Rejection {
        message: m.into(),
        hint: None,
    }
}

fn arg_doc(call: &Call, i: usize) -> Result<Json, Rejection> {
    match call.args.get(i) {
        None | Some(Json::Null) => Ok(Json::Object(Default::default())),
        Some(v @ Json::Object(_)) => Ok(v.clone()),
        Some(_) => Err(rej(tra!(
            AGENT_MCP_ARGUMENT_NUMBER_NAME_SHOULD_DOCUMENT,
            name = call.name,
            number = i + 1
        ))),
    }
}

fn arg_int(call: &Call) -> Result<i64, Rejection> {
    match call.args.first() {
        Some(Json::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64))
            .ok_or_else(|| rej(tra!(AGENT_MCP_NAME_NEEDS_INTEGER, name = call.name))),
        Some(Json::Object(o)) => o
            .get("$numberInt")
            .or_else(|| o.get("$numberLong"))
            .and_then(Json::as_str)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| rej(tra!(AGENT_MCP_NAME_NEEDS_INTEGER, name = call.name))),
        _ => Err(rej(tra!(AGENT_MCP_NAME_NEEDS_INTEGER, name = call.name))),
    }
}

/// Reads one mongo-shell statement and checks that it only reads.
/// Collections DBCubby makes while restoring a backup (`__dbc_…`, with a copy of the
/// documents): never for agents, named directly, through `getCollection` or in `$lookup`.
fn internal_collection(src: &str) -> Result<(), Rejection> {
    let low = src.to_ascii_lowercase();
    match low.find(super::sql::INTERNAL_PREFIX) {
        Some(i) => {
            let name: String = src.get(i..).unwrap_or("").chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            Err(rej(tra!(AGENT_MCP_N_INTERNAL_RESTORE_TABLE, n = name)))
        }
        None => Ok(()),
    }
}

pub fn check_statement(src: &str) -> Result<ReadOp, Rejection> {
    internal_collection(src)?;
    if let Some(c) = src.chars().find(|c| super::sql::suspicious_char(*c)) {
        return Err(rej(tra!(
            AGENT_MCP_STATEMENT_HAS_INVISIBLE_SPECIAL_CHARACTER_U,
            code = format!("{:04X}", c as u32)
        )));
    }
    let stmt = parse_statement(src).map_err(|e| {
        rej(tra!(
            AGENT_MCP_CANT_READ_STATEMENT_MESSAGE,
            message = e.message
        ))
    })?;
    let op = match stmt {
        Statement::Show(what) if what == "collections" || what == "tables" => {
            ReadOp::ListCollections { db: None }
        }
        Statement::Show(what) => {
            return Err(rej(tra!(AGENT_MCP_SHOW_WHAT_ISNT_SUPPORTED, what))
                .hint_text(tras!(AGENT_MCP_USE_LIST_DATABASES_TOOL_LIST)))
        }
        Statement::Use(_) => return Err(rej(tras!(AGENT_MCP_USE_ISNT_SUPPORTED_GIVE_DATABASE))),
        Statement::Database { db, call } => match call.name.as_str() {
            "getCollectionNames" => ReadOp::ListCollections { db },
            other => {
                return Err(
                    rej(tra!(AGENT_MCP_READ_ONLY_QUERIES_CANT_RUN_DB, other)).hint_text(tras!(
                        AGENT_MCP_ONLY_FIND_FINDONE_AGGREGATE_COUNTDOCUMENTS_DISTINC
                    )),
                )
            }
        },
        Statement::Collection {
            db,
            collection,
            call,
            chain,
        } => {
            let op = match call.name.as_str() {
                "find" | "findOne" => ReadOp::Find {
                    db,
                    collection,
                    filter: arg_doc(&call, 0)?,
                    projection: call.args.get(1).cloned().filter(|v| !v.is_null()),
                    sort: None,
                    skip: None,
                    limit: (call.name == "findOne").then_some(1),
                },
                "aggregate" => {
                    let pipeline = match call.args.first() {
                        Some(Json::Array(items)) => items.clone(),
                        // aggregate(stage1, stage2, …): the stages one by one.
                        Some(Json::Object(_)) => {
                            if !call.args.iter().all(Json::is_object) {
                                return Err(rej(tras!(AGENT_MCP_AGGREGATE_NEEDS_PIPELINE_ARRAY)));
                            }
                            call.args.clone()
                        }
                        _ => return Err(rej(tras!(AGENT_MCP_AGGREGATE_NEEDS_PIPELINE_ARRAY))),
                    };
                    ReadOp::Aggregate {
                        db,
                        collection,
                        pipeline,
                    }
                }
                "countDocuments" | "count" => ReadOp::Count {
                    db,
                    collection,
                    filter: arg_doc(&call, 0)?,
                },
                "distinct" => {
                    let field = call
                        .args
                        .first()
                        .and_then(Json::as_str)
                        .ok_or_else(|| rej(tras!(AGENT_MCP_FIRST_ARGUMENT_DISTINCT_FIELD_NAME)))?
                        .to_owned();
                    ReadOp::Distinct {
                        db,
                        collection,
                        field,
                        filter: arg_doc(&call, 1)?,
                    }
                }
                "getIndexes" | "getIndices" => ReadOp::ListIndexes { db, collection },
                "stats" => ReadOp::CollStats { db, collection },
                "mapReduce" => {
                    return Err(rej(tras!(AGENT_MCP_MAPREDUCE_ISNT_ALLOWED_RUNS_JAVASCRIPT)))
                }
                other => {
                    return Err(rej(tra!(AGENT_MCP_READ_ONLY_QUERIES_CANT_RUN, other))
                        .hint_text(tras!(AGENT_MCP_ONLY_FIND_FINDONE_AGGREGATE_COUNTDOCUMENTS)))
                }
            };
            apply_chain(op, &chain)?
        }
    };
    match &op {
        ReadOp::Find {
            filter,
            projection,
            sort,
            ..
        } => {
            check_value(filter)?;
            if let Some(p) = projection {
                check_value(p)?;
            }
            if let Some(s) = sort {
                check_value(s)?;
            }
        }
        ReadOp::Aggregate { pipeline, .. } => {
            for stage in pipeline {
                check_value(stage)?;
            }
        }
        ReadOp::Count { filter, .. } | ReadOp::Distinct { filter, .. } => check_value(filter)?,
        _ => {}
    }
    Ok(op)
}

fn apply_chain(mut op: ReadOp, chain: &[Call]) -> Result<ReadOp, Rejection> {
    for c in chain {
        match (&mut op, c.name.as_str()) {
            (ReadOp::Find { sort, .. }, "sort") => *sort = Some(arg_doc(c, 0)?),
            (ReadOp::Find { projection, .. }, "projection" | "project") => {
                *projection = Some(arg_doc(c, 0)?)
            }
            (ReadOp::Find { skip, .. }, "skip") => *skip = Some(arg_int(c)?.max(0) as u64),
            (ReadOp::Find { limit, .. }, "limit") => *limit = Some(arg_int(c)?),
            (
                _,
                "maxTimeMS" | "hint" | "collation" | "comment" | "batchSize" | "toArray" | "pretty",
            ) => {}
            (_, other) => return Err(rej(tra!(AGENT_MCP_OTHER_ISNT_SUPPORTED, other))),
        }
    }
    Ok(op)
}

trait HintText {
    fn hint_text(self, h: &str) -> Self;
}

impl HintText for Rejection {
    fn hint_text(mut self, h: &str) -> Self {
        self.hint = Some(h.to_owned());
        self
    }
}

/// A write an agent asks the owner to approve: what it is, for the estimate in the approval
/// window (documents matched, or inserted).
#[derive(Debug, Clone, PartialEq)]
pub enum WriteShape {
    /// insertOne / insertMany: documents to insert.
    Insert { collection: String, count: u64 },
    /// update*/replaceOne/delete*/findOneAnd*: the filter, and whether only one document.
    Filtered {
        collection: String,
        filter: Json,
        one: bool,
    },
    /// Anything else (createIndex, drop…): no estimate.
    Other,
}

/// Reads a write statement for the approval window. Statements that do not parse are refused;
/// server-side JavaScript is refused here too.
pub fn write_shape(src: &str) -> Result<(Option<String>, WriteShape), Rejection> {
    internal_collection(src)?;
    if let Some(c) = src.chars().find(|c| super::sql::suspicious_char(*c)) {
        return Err(rej(tra!(
            AGENT_MCP_STATEMENT_HAS_INVISIBLE_SPECIAL_CHARACTER,
            code = format!("{:04X}", c as u32)
        )));
    }
    let stmt = parse_statement(src).map_err(|e| {
        rej(tra!(
            AGENT_MCP_CANT_READ_STATEMENT_MESSAGE,
            message = e.message
        ))
    })?;
    match stmt {
        Statement::Collection {
            db,
            collection,
            call,
            ..
        } => {
            for a in &call.args {
                check_js(a)?;
            }
            let shape = match call.name.as_str() {
                "insertOne" => WriteShape::Insert {
                    collection,
                    count: 1,
                },
                "insertMany" => WriteShape::Insert {
                    collection,
                    count: call
                        .args
                        .first()
                        .and_then(Json::as_array)
                        .map(|a| a.len() as u64)
                        .unwrap_or(0),
                },
                "updateOne" | "deleteOne" | "replaceOne" | "findOneAndUpdate"
                | "findOneAndDelete" | "findOneAndReplace" => WriteShape::Filtered {
                    collection,
                    filter: arg_doc(&call, 0)?,
                    one: true,
                },
                "updateMany" | "deleteMany" => WriteShape::Filtered {
                    collection,
                    filter: arg_doc(&call, 0)?,
                    one: false,
                },
                "mapReduce" => return Err(rej(tras!(AGENT_MCP_MAPREDUCE_ISNT_ALLOWED))),
                _ => WriteShape::Other,
            };
            Ok((db, shape))
        }
        Statement::Database { db, call } => {
            for a in &call.args {
                check_js(a)?;
            }
            Ok((db, WriteShape::Other))
        }
        Statement::Show(_) | Statement::Use(_) => Err(rej(tras!(AGENT_MCP_ISNT_WRITE_OPERATION))),
    }
}

fn check_js(v: &Json) -> Result<(), Rejection> {
    match v {
        Json::Object(map) => {
            for (k, val) in map {
                if JS_OPERATORS.contains(&k.as_str()) || k == "$code" {
                    return Err(rej(tra!(AGENT_MCP_K_ISNT_ALLOWED_RUNS_JAVASCRIPT, k)));
                }
                check_js(val)?;
            }
            Ok(())
        }
        Json::Array(a) => a.iter().try_for_each(check_js),
        _ => Ok(()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Values nested 100,000 levels deep: statements an agent may send before anything is asked.
    pub(crate) fn nested() -> Vec<String> {
        let n = 100_000;
        let values = [
            format!("{}1{}", "{a: ".repeat(n), "}".repeat(n)),
            format!("{{a: {}1{}}}", "[".repeat(n), "]".repeat(n)),
            format!("{{a: {}", "[".repeat(n)),
            format!("{{a: {}1{}}}", "ObjectId(".repeat(n), ")".repeat(n)),
        ];
        let calls = ["find", "aggregate", "countDocuments", "insertOne", "deleteMany"];
        let mut all: Vec<String> = values.iter().flat_map(|v| calls.iter().map(move |c| format!("db.users.{c}({v})"))).collect();
        all.push(format!("db.users.find({{}}).sort({})", values[0]));
        all.push(format!("db.runCommand({})", values[0]));
        all.push(values[0].clone());
        all
    }

    #[test]
    fn pipelines_take_only_listed_stages() {
        let j = |s: &str| -> Vec<Json> { serde_json::from_str(s).unwrap() };
        for ok in [
            r#"[]"#,
            r#"[{"$match": {"a": 1}}, {"$group": {"_id": "$a", "n": {"$sum": 1}}}, {"$sort": {"n": -1}}, {"$limit": 5}]"#,
            r#"[{"$facet": {"a": [{"$count": "n"}], "b": [{"$sortByCount": "$c"}]}}]"#,
            r#"[{"$lookup": {"from": "o", "let": {"x": "$_id"}, "pipeline": [{"$match": {"$expr": {"$eq": ["$u", "$$x"]}}}], "as": "o"}}]"#,
            r#"[{"$unionWith": {"coll": "o", "pipeline": [{"$project": {"a": 1}}]}}]"#,
            r#"[{"$unionWith": "o"}]"#,
            r#"[{"$lookup": {"from": "o", "localField": "a", "foreignField": "b", "as": "x"}}]"#,
            // Atlas Search, first.
            r#"[{"$search": {"text": {"query": "x", "path": "a"}}}, {"$limit": 5}]"#,
            r#"[{"$searchMeta": {"facet": {"facets": {"c": {"type": "string", "path": "c"}}}}}]"#,
            r#"[{"$vectorSearch": {"index": "v", "path": "e", "queryVector": [0.1], "numCandidates": 10, "limit": 5}}]"#,
            r#"[{"$match": {}}, {"$unionWith": {"coll": "o", "pipeline": [{"$search": {"text": {"query": "x", "path": "a"}}}]}}]"#,
            r#"[{"$lookup": {"from": "o", "pipeline": [{"$vectorSearch": {}}], "as": "x"}}]"#,
        ] {
            assert!(check_stages(&j(ok)).is_ok(), "{ok}");
        }
        for (pipeline, search) in [(r#"[{"$search": {}}, {"$limit": 1}]"#, Some("$search")), (r#"[{"$match": {}}, {"$search": {}}]"#, None), (r#"[]"#, None)] {
            assert_eq!(searches(&j(pipeline)), search, "{pipeline}");
        }
        for bad in [
            r#"[{"$out": "x"}]"#,
            r#"[{"$merge": {"into": "x"}}]"#,
            r#"[{"$currentOp": {}}]"#,
            r#"[{"$listSessions": {}}]"#,
            r#"[{"$documents": [{"a": 1}]}]"#,
            r#"[{"$listCatalog": {}}]"#,
            r#"[{"$nosuchstage": {}}]"#,
            r#"[{"$facet": {"a": [{"$listCatalog": {}}]}}]"#,
            r#"[{"$lookup": {"from": "o", "pipeline": [{"$unionWith": {"coll": "p", "pipeline": [{"$planCacheStats": {}}]}}], "as": "x"}}]"#,
            r#"[{"$match": {}, "$limit": 1}]"#,
            r#"[{}]"#,
            r#"[1]"#,
            r#"[{"$facet": [1]}]"#,
            r#"[{"$lookup": {"from": "o", "pipeline": {"$match": {}}, "as": "x"}}]"#,
            // Atlas Search anywhere but first, and in $facet.
            r#"[{"$match": {}}, {"$search": {}}]"#,
            r#"[{"$search": {}}, {"$searchMeta": {}}]"#,
            r#"[{"$facet": {"a": [{"$search": {}}]}}]"#,
            r#"[{"$unionWith": {"coll": "o", "pipeline": [{"$match": {}}, {"$vectorSearch": {}}]}}]"#,
            r#"[{"$listSearchIndexes": {}}]"#,
        ] {
            assert!(check_stages(&j(bad)).is_err(), "{bad}");
        }
        let deep = format!("{}[]{}", r#"[{"$facet": {"a": "#.repeat(34), "}}]".repeat(34));
        assert!(check_stages(&j(&deep)).is_err());
    }

    #[test]
    fn mongodb_s_own_databases() {
        for db in ["admin", "local", "config", "Config", " LOCAL "] {
            assert!(own_database(db), "{db}");
        }
        for db in ["app", "configs", "local2", "administration"] {
            assert!(!own_database(db), "{db}");
        }
    }

    #[test]
    fn nested_too_deep_is_an_error() {
        for s in nested() {
            assert!(check_statement(&s).is_err(), "{}", &s[..60]);
            assert!(write_shape(&s).is_err(), "{}", &s[..60]);
        }
    }

    #[test]
    fn reads() {
        assert!(matches!(
            check_statement("db.users.find({age: {$gt: 3}}).sort({age: -1}).limit(5)").unwrap(),
            ReadOp::Find { limit: Some(5), .. }
        ));
        assert!(matches!(
            check_statement(
                "db.users.aggregate([{$match: {a: 1}}, {$group: {_id: '$a', n: {$sum: 1}}}])"
            )
            .unwrap(),
            ReadOp::Aggregate { .. }
        ));
        assert!(matches!(
            check_statement("db.users.countDocuments({})").unwrap(),
            ReadOp::Count { .. }
        ));
        assert!(matches!(
            check_statement("db.users.distinct('city')").unwrap(),
            ReadOp::Distinct { .. }
        ));
        assert!(matches!(
            check_statement("db.users.getIndexes()").unwrap(),
            ReadOp::ListIndexes { .. }
        ));
        assert!(matches!(
            check_statement("db.users.stats()").unwrap(),
            ReadOp::CollStats { .. }
        ));
        assert!(matches!(
            check_statement("show collections").unwrap(),
            ReadOp::ListCollections { .. }
        ));
        assert!(matches!(
            check_statement(
                "db.getSiblingDB('x').users.findOne({_id: ObjectId('64b7f0c2a1b2c3d4e5f60718')})"
            )
            .unwrap(),
            ReadOp::Find { limit: Some(1), .. }
        ));
    }

    #[test]
    fn writes_and_javascript_are_rejected() {
        for s in [
            "db.users.insertOne({a: 1})",
            "db.users.updateMany({}, {$set: {a: 1}})",
            "db.users.deleteMany({})",
            "db.users.drop()",
            "db.dropDatabase()",
            "db.runCommand({drop: 'users'})",
            "db.users.aggregate([{$out: 'x'}])",
            "db.users.aggregate([{$match: {}}, {$merge: {into: 'x'}}])",
            "db.users.aggregate([{$facet: {a: [{$out: 'x'}]}}])",
            "db.users.find({$where: 'this.a == 1'})",
            "db.users.find({a: {$elemMatch: {$where: 'sleep(1000)'}}})",
            "db.users.aggregate([{$project: {x: {$function: {body: 'function(){}', args: [], lang: 'js'}}}}])",
            "db.users.aggregate([{$group: {_id: 1, x: {$accumulator: {}}}}])",
            "db.users.mapReduce('function(){}', 'function(){}', {out: 'x'})",
            "db.users.find().forEach(printjson)",
            "use admin",
            "show dbs",
            "db.users.find({}); db.users.drop()",
            "db.users.find({a: '\u{200b}'})",
            "db.users.aggregate([{$planCacheStats: {}}])",
            "db.users.aggregate([{$match: {}}, {$unionWith: {coll: 'x', pipeline: [{$planCacheStats: {}}]}}])",
            "db.users.aggregate([{$changeStream: {}}])",
            "db.users.aggregate([{$changeStream: {fullDocument: 'updateLookup'}}, {$match: {}}])",
            "db.users.aggregate([{$lookup: {from: 'x', pipeline: [{$changeStream: {}}], as: 'y'}}])",
            "db.users.aggregate([{$currentOp: {allUsers: true}}])",
            "db.users.aggregate([{$listSampledQueries: {}}])",
            "db.users.aggregate([{$queryStats: {}}])",
        ] {
            assert!(check_statement(s).is_err(), "should reject {s}");
        }
        assert!(check_statement("db.users.aggregate([{$indexStats: {}}])").is_ok());
        assert!(check_statement("db.users.aggregate([{$match: {note: '$planCacheStats'}}])").is_ok());
    }

    #[test]
    fn write_shapes() {
        assert_eq!(
            write_shape("db.users.insertMany([{a: 1}, {a: 2}])")
                .unwrap()
                .1,
            WriteShape::Insert {
                collection: "users".into(),
                count: 2
            }
        );
        assert!(matches!(
            write_shape("db.users.updateMany({a: 1}, {$set: {b: 2}})")
                .unwrap()
                .1,
            WriteShape::Filtered { one: false, .. }
        ));
        assert!(write_shape("db.users.updateMany({$where: '1'}, {$set: {b: 2}})").is_err());
    }
}
