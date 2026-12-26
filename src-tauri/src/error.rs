//! Error type shared by drivers and commands.
//!
//! Errors cross the IPC boundary as `{ kind, message, detail?, hint?, code?, position? }`
//! so the UI can show something readable instead of a debug dump.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// Could not reach / authenticate with the server, file missing, etc.
    Connection,
    /// The server rejected a statement.
    Query,
    /// Bad or missing configuration (unknown connection id, invalid input).
    Config,
    /// Feature or database type not implemented yet.
    Unsupported,
    /// macOS keychain failure.
    Keychain,
    /// Anything else (I/O, serialization, panics in blocking tasks).
    Internal,
}

/// Code of a connection that was there and dropped (server restarted, network or tunnel
/// gone), unlike one that couldn't be made: the app says so instead of "can't connect".
pub const CONNECTION_LOST: &str = "CONNECTION_LOST";

#[derive(Debug, Clone, Serialize)]
pub struct DbError {
    pub kind: ErrorKind,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Vendor error code (SQLSTATE for PostgreSQL, extended result code for SQLite).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// 1-based character offset into the statement, when the server reports one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<u32>,
    /// Structured details for the UI, e.g. the host key to confirm for `SSH_HOST_KEY_UNKNOWN`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Box<serde_json::Value>>,
}

pub type DbResult<T> = Result<T, DbError>;

impl DbError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            detail: None,
            hint: None,
            code: None,
            position: None,
            data: None,
        }
    }

    /// Where on the server it happened (PostgreSQL CONTEXT, e.g. `PL/pgSQL function f() line 3
    /// at RAISE`), kept in `data.context`: tells the AI fix request that the message came from
    /// the database's own code.
    pub fn context(&self) -> Option<&str> {
        self.data.as_ref()?.get("context")?.as_str()
    }

    pub fn connection(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Connection, message)
    }

    pub fn query(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Query, message)
    }

    pub fn config(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Config, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Internal, message)
    }

    pub fn unsupported(what: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unsupported, what)
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    /// Adds the fields of `extra` (an object) to `data`, keeping what is there: what the driver
    /// put in (SQLite's extended code, PostgreSQL's context) is what the interface reads to say
    /// what went wrong. A field of the same name is replaced; `data` that isn't an object is.
    pub fn add_data(mut self, extra: serde_json::Value) -> Self {
        let serde_json::Value::Object(extra) = extra else { return self };
        match self.data.as_deref_mut() {
            Some(serde_json::Value::Object(map)) => map.extend(extra),
            _ => self.data = Some(Box::new(serde_json::Value::Object(extra))),
        }
        self
    }

    /// Met before anything of the statement could have been done: it wasn't sent, or the server
    /// refused all of it. Kept in `data.notDone`.
    pub fn not_done(mut self) -> Self {
        self.data = Some(Box::new(serde_json::json!({ "notDone": true })));
        self
    }

    pub fn was_not_done(&self) -> bool {
        self.data.as_ref().is_some_and(|d| d["notDone"] == true)
    }
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)?;
        if let Some(d) = &self.detail {
            write!(f, " ({d})")?;
        }
        Ok(())
    }
}

impl std::error::Error for DbError {}

impl From<tokio::task::JoinError> for DbError {
    fn from(e: tokio::task::JoinError) -> Self {
        DbError::internal(tr!(ERR_BACKGROUND_TASK, e))
    }
}

impl From<std::io::Error> for DbError {
    fn from(e: std::io::Error) -> Self {
        DbError::internal(e.to_string())
    }
}

impl From<serde_json::Error> for DbError {
    fn from(e: serde_json::Error) -> Self {
        DbError::internal(tr!(ERR_CONFIG_FORMAT, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn add_data_keeps_what_the_driver_put_in() {
        let mut e = DbError::query("UNIQUE constraint failed: t.u");
        e.data = Some(Box::new(json!({ "sqliteExtended": 2067, "change": 9 })));
        let e = e.add_data(json!({ "change": 0, "conflict": false }));
        assert_eq!(e.data.as_deref(), Some(&json!({ "sqliteExtended": 2067, "change": 0, "conflict": false })));
        // Nothing there, or not an object: the fields alone.
        let e = DbError::query("x").add_data(json!({ "change": 1 }));
        assert_eq!(e.data.as_deref(), Some(&json!({ "change": 1 })));
        let mut e = DbError::query("x");
        e.data = Some(Box::new(json!("odd")));
        assert_eq!(e.add_data(json!({ "change": 2 })).data.as_deref(), Some(&json!({ "change": 2 })));
    }
}
