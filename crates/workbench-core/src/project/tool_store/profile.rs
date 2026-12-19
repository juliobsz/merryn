//! Commit all project sections of a configuration profile in one transaction.
use super::ToolStore;
use crate::{ProjectId, ScopeKind, ScopePattern};
use rusqlite::{TransactionBehavior, params};

impl ToolStore {
    /// Replace the selected documents and optionally the scope rules of the
    /// expected project. The caller can finish its non-database changes in
    /// `before_commit`. An error there also rolls back the SQLite transaction.
    pub fn write_profile(
        &self,
        expected: &ProjectId,
        documents: &[(&str, &str, serde_json::Value)],
        scope: Option<&[(ScopeKind, ScopePattern)]>,
        before_commit: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let mut conn = self.open(true).map_err(|e| e.to_string())?;
        let sql = |e: rusqlite::Error| e.to_string();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let project: String = tx
            .query_row(
                "SELECT project_id FROM project WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if project != expected.as_str() {
            return Err("The project changed during import.".into());
        }
        let now = crate::capture::now_ms();
        for (collection, id, value) in documents {
            tx.execute(
                "INSERT INTO tool_documents (collection,id,json,updated_at_ms)
                VALUES (?1,?2,?3,?4) ON CONFLICT(collection,id) DO UPDATE
                SET json=excluded.json, updated_at_ms=excluded.updated_at_ms",
                params![collection, id, value.to_string(), now],
            )
            .map_err(sql)?;
        }
        if let Some(rules) = scope {
            tx.execute("DELETE FROM scope_rules", []).map_err(sql)?;
            for (kind, pattern) in rules {
                tx.execute(
                    "INSERT INTO scope_rules (kind,pattern,created_at_ms) VALUES (?1,?2,?3)",
                    params![kind.as_str(), pattern.to_string(), now],
                )
                .map_err(sql)?;
            }
        }
        before_commit()?;
        tx.commit().map_err(sql)
    }
}
