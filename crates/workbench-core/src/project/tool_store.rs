//! Generic JSON document store for tool state (rules, sessions, findings,
//! settings…), keyed by `(collection, id)`.
//!
//! The table is additive (`CREATE TABLE IF NOT EXISTS`), so it appears in any
//! project this build opens without a format bump. Each tool owns one or more
//! collections, named after the tool (`proxy.settings`, `fuzzer.attacks`).
//! Values are serde types stored as JSON text.
//!
//! [`ToolStore`] writes through short-lived side connections, like
//! annotations and scope edits, so tools can save state while the engine's
//! writer thread holds the main connection. SQLite serializes the writes.

mod profile;

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::{ProjectError, ProjectInfo};

pub(crate) const TOOL_DOCUMENTS_TABLE: &str = "
CREATE TABLE IF NOT EXISTS tool_documents (
    collection    TEXT    NOT NULL CHECK (length(collection) > 0),
    id            TEXT    NOT NULL,
    json          TEXT    NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (collection, id)
) STRICT, WITHOUT ROWID;
";

/// How long a tool write waits for the engine writer's transaction.
const TOOL_STORE_BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

pub(crate) fn ensure_table(conn: &Connection, path: &Path) -> Result<(), ProjectError> {
    conn.execute_batch(TOOL_DOCUMENTS_TABLE)
        .map_err(|err| ProjectError::sqlite(path, err))
}

/// Errors from the tool store.
#[derive(Debug)]
pub enum ToolStoreError {
    Project(ProjectError),
    /// The stored or given value is not valid JSON for the requested type.
    Json(serde_json::Error),
}

impl std::fmt::Display for ToolStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Project(err) => write!(f, "{err}"),
            Self::Json(err) => write!(f, "tool document is not valid JSON: {err}"),
        }
    }
}

impl std::error::Error for ToolStoreError {}

impl From<ProjectError> for ToolStoreError {
    fn from(err: ProjectError) -> Self {
        Self::Project(err)
    }
}

impl From<serde_json::Error> for ToolStoreError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

/// One stored document as raw JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolDocument {
    pub collection: String,
    pub id: String,
    pub json: String,
    pub updated_at_ms: i64,
}

/// Typed access to the open project's `tool_documents` table. Cheap to
/// clone; every call opens its own short-lived connection.
#[derive(Clone, Debug)]
pub struct ToolStore {
    path: PathBuf,
}

impl ToolStore {
    pub(crate) fn for_info(info: &ProjectInfo) -> Self {
        Self {
            path: info.path.clone(),
        }
    }

    fn open(&self, write: bool) -> Result<Connection, ProjectError> {
        let flags = if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        } | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_EXRESCODE;
        let conn = Connection::open_with_flags(&self.path, flags)
            .map_err(|err| ProjectError::sqlite(&self.path, err))?;
        super::persist_wal(&conn, &self.path)?;
        super::set_checkpoint_on_close(&conn, false, &self.path)?;
        conn.busy_timeout(TOOL_STORE_BUSY_TIMEOUT)
            .map_err(|err| ProjectError::sqlite(&self.path, err))?;
        if write {
            ensure_table(&conn, &self.path)?;
        }
        Ok(conn)
    }

    fn close(&self, conn: Connection) -> Result<(), ProjectError> {
        conn.close()
            .map_err(|(_, err)| ProjectError::sqlite(&self.path, err))
    }

    /// Reads one raw document.
    pub fn get_raw(
        &self,
        collection: &str,
        id: &str,
    ) -> Result<Option<ToolDocument>, ProjectError> {
        let conn = self.open(false)?;
        let row = conn
            .query_row(
                "SELECT json, updated_at_ms FROM tool_documents WHERE collection = ?1 AND id = ?2",
                params![collection, id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional();
        let row = match row {
            Ok(row) => row,
            // The table appears with the first write.
            Err(rusqlite::Error::SqliteFailure(_, Some(msg))) if msg.contains("no such table") => {
                None
            }
            Err(err) => return Err(ProjectError::sqlite(&self.path, err)),
        };
        self.close(conn)?;
        Ok(row.map(|(json, updated_at_ms)| ToolDocument {
            collection: collection.to_string(),
            id: id.to_string(),
            json,
            updated_at_ms,
        }))
    }

    /// Reads and deserializes one document.
    pub fn get<T: DeserializeOwned>(
        &self,
        collection: &str,
        id: &str,
    ) -> Result<Option<T>, ToolStoreError> {
        match self.get_raw(collection, id)? {
            Some(doc) => Ok(Some(serde_json::from_str(&doc.json)?)),
            None => Ok(None),
        }
    }

    /// Inserts or replaces one raw JSON document. The text must parse as JSON.
    pub fn put_raw(&self, collection: &str, id: &str, json: &str) -> Result<(), ToolStoreError> {
        serde_json::from_str::<serde_json::Value>(json)?;
        if collection.is_empty() {
            return Err(ProjectError::InvalidArgument {
                reason: "tool document collection must not be empty",
            }
            .into());
        }
        let conn = self.open(true)?;
        let result = conn
            .execute(
                "INSERT INTO tool_documents (collection, id, json, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (collection, id) DO UPDATE
                 SET json = excluded.json, updated_at_ms = excluded.updated_at_ms",
                params![collection, id, json, crate::capture::now_ms()],
            )
            .map_err(|err| ProjectError::sqlite(&self.path, err));
        self.close(conn)?;
        result?;
        Ok(())
    }

    /// Serializes and stores one document.
    pub fn put<T: Serialize + ?Sized>(
        &self,
        collection: &str,
        id: &str,
        value: &T,
    ) -> Result<(), ToolStoreError> {
        let json = serde_json::to_string(value)?;
        self.put_raw(collection, id, &json)
    }

    /// Every raw document of a collection, ordered by ID.
    pub fn list_raw(&self, collection: &str) -> Result<Vec<ToolDocument>, ProjectError> {
        let conn = self.open(false)?;
        let docs = (|| {
            let mut stmt = conn.prepare(
                "SELECT id, json, updated_at_ms FROM tool_documents
                 WHERE collection = ?1 ORDER BY id",
            )?;
            stmt.query_map([collection], |row| {
                Ok(ToolDocument {
                    collection: collection.to_string(),
                    id: row.get(0)?,
                    json: row.get(1)?,
                    updated_at_ms: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })();
        let docs = match docs {
            Ok(docs) => docs,
            Err(rusqlite::Error::SqliteFailure(_, Some(msg))) if msg.contains("no such table") => {
                Vec::new()
            }
            Err(err) => return Err(ProjectError::sqlite(&self.path, err)),
        };
        self.close(conn)?;
        Ok(docs)
    }

    /// Every document of a collection, deserialized, ordered by ID.
    pub fn list<T: DeserializeOwned>(
        &self,
        collection: &str,
    ) -> Result<Vec<(String, T)>, ToolStoreError> {
        self.list_raw(collection)?
            .into_iter()
            .map(|doc| Ok((doc.id, serde_json::from_str(&doc.json)?)))
            .collect()
    }

    /// Removes one document; returns whether it existed.
    pub fn delete(&self, collection: &str, id: &str) -> Result<bool, ProjectError> {
        let conn = self.open(true)?;
        let result = conn
            .execute(
                "DELETE FROM tool_documents WHERE collection = ?1 AND id = ?2",
                params![collection, id],
            )
            .map_err(|err| ProjectError::sqlite(&self.path, err));
        self.close(conn)?;
        Ok(result? > 0)
    }

    /// Removes every document of a collection; returns how many existed.
    pub fn clear(&self, collection: &str) -> Result<usize, ProjectError> {
        let conn = self.open(true)?;
        let result = conn
            .execute(
                "DELETE FROM tool_documents WHERE collection = ?1",
                params![collection],
            )
            .map_err(|err| ProjectError::sqlite(&self.path, err));
        self.close(conn)?;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::Project;

    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Rule {
        pattern: String,
        enabled: bool,
    }

    #[test]
    fn typed_round_trip_list_and_delete_while_main_connection_is_open() {
        let dir = std::env::temp_dir().join(format!(
            "wb-tool-store-{}-{}",
            std::process::id(),
            crate::capture::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.wbproj");
        let project = Project::create(&path).unwrap();
        let store = ToolStore::for_info(project.info());
        assert_eq!(store.get::<Rule>("mr.rules", "a").unwrap(), None);
        assert!(store.list::<Rule>("mr.rules").unwrap().is_empty());
        let rule = Rule {
            pattern: "x".into(),
            enabled: true,
        };
        store.put("mr.rules", "b", &rule).unwrap();
        store
            .put(
                "mr.rules",
                "a",
                &Rule {
                    pattern: "y".into(),
                    enabled: false,
                },
            )
            .unwrap();
        store.put("other", "a", &1u32).unwrap();
        assert_eq!(store.get::<Rule>("mr.rules", "b").unwrap(), Some(rule));
        let listed = store.list::<Rule>("mr.rules").unwrap();
        assert_eq!(
            listed.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert!(store.put_raw("mr.rules", "c", "{not json").is_err());
        assert!(store.delete("mr.rules", "a").unwrap());
        assert!(!store.delete("mr.rules", "a").unwrap());
        assert_eq!(store.clear("mr.rules").unwrap(), 1);
        assert_eq!(store.get::<u32>("other", "a").unwrap(), Some(1));
        project.close().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
