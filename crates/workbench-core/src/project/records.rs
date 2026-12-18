//! Schema v5 exchange provenance, derived (edited) message revisions and
//! single-transaction recording of fully buffered exchanges.
//!
//! - Every exchange records the tool that produced it (`source`, validated
//!   in Rust, no CHECK constraint), an optional tool reference (`source_ref`,
//!   for example a replay tab or fuzz attack ID), the exchange it was derived
//!   from (`origin_exchange_id`) and the URL `scheme`.
//! - A hook or tool that edits a message stores the edited version as a
//!   derived revision pointing at the original (`source_revision_id`). The
//!   original stays as captured evidence; derived revisions carry `method`,
//!   `target` and `applied_by`.
//! - [`record_complete_exchange`] stores a request and its response in one
//!   transaction, for outbound sends that buffer both messages.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::ProjectError;
use super::exchange::{
    BodyCaptureLayer, BodyId, ConnectionId, DEFAULT_BODY_CHUNK_SIZE, ExchangeId, ExchangeSummary,
    FinishExchange, HeaderFidelity, HeaderField, ListOrder, MessageDirection, NewBody,
    ReadCounters, ReadSnapshot, RevisionId, SUMMARY_COLUMNS, TerminalOutcome, bump, insert_body,
    insert_headers, parse_exchange_summary_row, to_sql_i64,
};

/// Schema v5 additions, applied on creation and by the v4 → v5 migration.
/// Existing tables only gain nullable or defaulted columns; enum-like values
/// are validated in Rust.
pub(crate) const SCHEMA_V5_EXTENSIONS: &str = "
ALTER TABLE exchanges ADD COLUMN source TEXT NOT NULL DEFAULT 'proxy';
ALTER TABLE exchanges ADD COLUMN source_ref TEXT;
ALTER TABLE exchanges ADD COLUMN origin_exchange_id INTEGER;
ALTER TABLE exchanges ADD COLUMN scheme TEXT;
ALTER TABLE message_revisions ADD COLUMN method TEXT;
ALTER TABLE message_revisions ADD COLUMN target TEXT;
ALTER TABLE message_revisions ADD COLUMN applied_by TEXT;
UPDATE exchanges SET scheme = CASE
    WHEN method = 'CONNECT' THEN CASE
        WHEN terminal_reason LIKE '%inspected TLS session%'
          OR terminal_reason LIKE 'client trust: rejected%' THEN 'https'
        ELSE NULL END
    WHEN EXISTS (
        SELECT 1 FROM connections c
        WHERE c.id = exchanges.connection_id AND c.negotiated_protocol LIKE '%tls%'
    ) THEN 'https'
    ELSE 'http' END;
CREATE INDEX idx_exchanges_source_seq ON exchanges (source, seq DESC);
";

/// Provenance stored with a new exchange.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExchangeOrigin {
    /// Producing tool, such as `proxy`, `replay` or `fuzzer`
    /// ([`crate::net::RequestSource::as_str`]). Lowercase ASCII letters,
    /// digits, `_` and `-`, at most 32 bytes.
    pub source: String,
    /// Free-form tool reference (tab, attack or scan ID).
    pub source_ref: Option<String>,
    /// Exchange this one was derived from (for example the replayed one).
    pub origin_exchange_id: Option<ExchangeId>,
    /// `http`, `https`, `ws` or `wss`; `None` derives it from the method and
    /// connection (an opaque `CONNECT` keeps none).
    pub scheme: Option<String>,
}

impl ExchangeOrigin {
    pub fn new(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            source_ref: None,
            origin_exchange_id: None,
            scheme: None,
        }
    }

    pub fn from_source(source: crate::net::RequestSource) -> Self {
        Self::new(source.as_str())
    }

    pub fn with_scheme(mut self, scheme: &str) -> Self {
        self.scheme = Some(scheme.to_string());
        self
    }

    pub(crate) fn validate(&self) -> Result<(), ProjectError> {
        validate_source(&self.source)?;
        if let Some(scheme) = &self.scheme
            && !matches!(scheme.as_str(), "http" | "https" | "ws" | "wss")
        {
            return Err(ProjectError::InvalidArgument {
                reason: "exchange scheme must be http, https, ws or wss",
            });
        }
        Ok(())
    }
}

pub(crate) fn validate_source(source: &str) -> Result<(), ProjectError> {
    let ok = !source.is_empty()
        && source.len() <= 32
        && source
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(ProjectError::InvalidArgument {
            reason: "exchange source must be 1-32 lowercase ASCII letters, digits, '_' or '-'",
        })
    }
}

/// The response half of a [`CompleteExchange`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompleteResponse {
    pub status_code: u16,
    pub reason_phrase: Option<String>,
    pub protocol_version: String,
    pub headers: Vec<HeaderField>,
    /// Body after transfer decoding; `None` when the response has no body.
    pub body: Option<Vec<u8>>,
    pub recorded_at_ms: i64,
}

/// A fully buffered exchange, stored in one transaction by
/// [`Project::record_complete_exchange`](super::Project::record_complete_exchange).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompleteExchange {
    pub origin: ExchangeOrigin,
    pub connection_id: Option<ConnectionId>,
    pub method: String,
    pub authority: String,
    pub path: String,
    pub protocol_version: String,
    pub request_headers: Vec<HeaderField>,
    pub request_body: Option<Vec<u8>>,
    pub fidelity: HeaderFidelity,
    pub started_at_ms: i64,
    pub response: Option<CompleteResponse>,
    /// Terminal state. `Complete` requires a response.
    pub finish: FinishExchange,
}

/// IDs assigned by [`record_complete_exchange`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordedExchange {
    pub exchange_id: ExchangeId,
    pub seq: i64,
    pub request_revision_id: RevisionId,
    pub response_revision_id: Option<RevisionId>,
}

/// An edited version of an exchange's request or response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DerivedRevision {
    pub exchange_id: ExchangeId,
    pub direction: MessageDirection,
    /// Revision it was derived from; `None` uses the original revision of
    /// `direction`.
    pub source_revision_id: Option<RevisionId>,
    /// Request method (requests only).
    pub method: Option<String>,
    /// Request target as sent (requests only).
    pub target: Option<String>,
    /// Response status (responses only).
    pub status_code: Option<u16>,
    pub reason_phrase: Option<String>,
    pub protocol_version: String,
    pub headers: Vec<HeaderField>,
    pub body: Option<Vec<u8>>,
    /// What produced the edit (hook or tool name).
    pub applied_by: String,
    pub recorded_at_ms: i64,
}

/// Inserts a body record holding `bytes` in full, marked complete.
fn insert_complete_body(
    tx: &rusqlite::Transaction<'_>,
    layer: BodyCaptureLayer,
    bytes: &[u8],
    path: &Path,
) -> Result<BodyId, ProjectError> {
    let sql = |err| ProjectError::sqlite(path, err);
    let len = bytes.len() as u64;
    let body_id = insert_body(
        tx,
        &NewBody {
            capture_layer: layer,
            expected_len: Some(len),
            chunk_limit: None,
        },
        path,
    )?;
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO body_chunks (body_id, offset, end_offset, data)
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .map_err(sql)?;
        let mut offset = 0i64;
        for slice in bytes.chunks(DEFAULT_BODY_CHUNK_SIZE) {
            let end = offset + slice.len() as i64;
            stmt.execute(params![body_id.as_i64(), offset, end, slice])
                .map_err(sql)?;
            offset = end;
        }
    }
    tx.execute(
        "UPDATE bodies SET committed_len = ?1, completeness = 'complete' WHERE id = ?2",
        params![
            to_sql_i64(len, "body length exceeds SQLite integer range")?,
            body_id.as_i64()
        ],
    )
    .map_err(sql)?;
    Ok(body_id)
}

/// Stores a fully buffered exchange, its messages, headers and bodies in one
/// transaction.
pub(crate) fn record_complete_exchange(
    conn: &mut Connection,
    path: &Path,
    exchange: &CompleteExchange,
) -> Result<RecordedExchange, ProjectError> {
    exchange.origin.validate()?;
    if exchange.method.is_empty() {
        return Err(ProjectError::InvalidArgument {
            reason: "request method must not be empty",
        });
    }
    if exchange.finish.outcome == TerminalOutcome::Complete && exchange.response.is_none() {
        return Err(ProjectError::InvalidArgument {
            reason: "a complete exchange needs a response",
        });
    }
    if let Some(response) = &exchange.response
        && !(100..=999).contains(&response.status_code)
    {
        return Err(ProjectError::InvalidArgument {
            reason: "response status code must be between 100 and 999",
        });
    }
    let duration_ms = exchange
        .finish
        .duration_ms
        .map(|d| to_sql_i64(d, "duration_ms exceeds SQLite integer range"))
        .transpose()?;
    let sql = |err| ProjectError::sqlite(path, err);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    let seq: i64 = tx
        .query_row(
            "UPDATE project_state
             SET next_exchange_seq = next_exchange_seq + 1
             WHERE singleton = 1
             RETURNING next_exchange_seq - 1",
            [],
            |row| row.get(0),
        )
        .map_err(sql)?;
    let state = exchange.finish.outcome.exchange_state();
    tx.execute(
        &format!(
            "INSERT INTO exchanges (
                 seq, connection_id, stream_id, method, authority, path,
                 status_code, started_at_ms, ended_at_ms, duration_ms,
                 state, error_category, terminal_reason,
                 source, source_ref, origin_exchange_id, scheme
             )
             VALUES (?1, ?2, NULL, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?3, ?12, ?13,
                     ?14, ?15, ?16, COALESCE(?11, {}))",
            super::exchange::DERIVED_SCHEME
        ),
        params![
            seq,
            exchange.connection_id.map(ConnectionId::as_i64),
            state.as_str(),
            &exchange.method,
            &exchange.authority,
            &exchange.path,
            exchange.response.as_ref().map(|r| i64::from(r.status_code)),
            exchange.started_at_ms,
            exchange.finish.ended_at_ms,
            duration_ms,
            exchange.origin.scheme.as_deref(),
            exchange.finish.error_category.map(|c| c.as_str()),
            exchange.finish.reason.as_deref(),
            &exchange.origin.source,
            exchange.origin.source_ref.as_deref(),
            exchange.origin.origin_exchange_id.map(ExchangeId::as_i64),
        ],
    )
    .map_err(sql)?;
    let exchange_id = ExchangeId::from_raw(tx.last_insert_rowid());
    let message_state = exchange.finish.outcome.message_state();

    let request_body = exchange
        .request_body
        .as_deref()
        .map(|b| insert_complete_body(&tx, BodyCaptureLayer::PostTransferPreContentDecode, b, path))
        .transpose()?;
    // The request was sent in full whenever a response exists.
    let request_state = if exchange.response.is_some() {
        "complete"
    } else {
        message_state.as_str()
    };
    tx.execute(
        "INSERT INTO message_revisions (
             exchange_id, direction, source_revision_id, protocol_version,
             status_code, reason_phrase, fidelity, body_id,
             state, error_category, terminal_reason, recorded_at_ms
         )
         VALUES (?1, 'request', NULL, ?2, NULL, NULL, ?3, ?4, ?5, NULL, NULL, ?6)",
        params![
            exchange_id.as_i64(),
            &exchange.protocol_version,
            exchange.fidelity.as_str(),
            request_body.map(BodyId::as_i64),
            request_state,
            exchange.started_at_ms,
        ],
    )
    .map_err(sql)?;
    let request_revision_id = RevisionId::from_raw(tx.last_insert_rowid());
    insert_headers(&tx, request_revision_id, &exchange.request_headers, path)?;

    let mut response_revision_id = None;
    if let Some(response) = &exchange.response {
        let body = response
            .body
            .as_deref()
            .map(|b| {
                insert_complete_body(&tx, BodyCaptureLayer::PostTransferPreContentDecode, b, path)
            })
            .transpose()?;
        tx.execute(
            "INSERT INTO message_revisions (
                 exchange_id, direction, source_revision_id, protocol_version,
                 status_code, reason_phrase, fidelity, body_id,
                 state, error_category, terminal_reason, recorded_at_ms
             )
             VALUES (?1, 'response', NULL, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                exchange_id.as_i64(),
                &response.protocol_version,
                i64::from(response.status_code),
                response.reason_phrase.as_deref(),
                exchange.fidelity.as_str(),
                body.map(BodyId::as_i64),
                message_state.as_str(),
                exchange.finish.error_category.map(|c| c.as_str()),
                exchange.finish.reason.as_deref(),
                response.recorded_at_ms,
            ],
        )
        .map_err(sql)?;
        let revision = RevisionId::from_raw(tx.last_insert_rowid());
        insert_headers(&tx, revision, &response.headers, path)?;
        response_revision_id = Some(revision);
    }
    tx.commit().map_err(sql)?;
    Ok(RecordedExchange {
        exchange_id,
        seq,
        request_revision_id,
        response_revision_id,
    })
}

/// Stores an edited message as a derived revision of the exchange's
/// original (or the given) revision. Works on finished exchanges too.
pub(crate) fn record_derived_revision(
    conn: &mut Connection,
    path: &Path,
    derived: &DerivedRevision,
) -> Result<RevisionId, ProjectError> {
    if derived.applied_by.trim().is_empty() {
        return Err(ProjectError::InvalidArgument {
            reason: "a derived revision must name what produced it",
        });
    }
    if let Some(status) = derived.status_code
        && !(100..=999).contains(&status)
    {
        return Err(ProjectError::InvalidArgument {
            reason: "response status code must be between 100 and 999",
        });
    }
    let sql = |err| ProjectError::sqlite(path, err);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    let source: Option<i64> = match derived.source_revision_id {
        Some(id) => tx
            .query_row(
                "SELECT id FROM message_revisions
                 WHERE id = ?1 AND exchange_id = ?2 AND direction = ?3",
                params![
                    id.as_i64(),
                    derived.exchange_id.as_i64(),
                    derived.direction.as_str()
                ],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?,
        None => tx
            .query_row(
                "SELECT id FROM message_revisions
                 WHERE exchange_id = ?1 AND direction = ?2 AND source_revision_id IS NULL",
                params![derived.exchange_id.as_i64(), derived.direction.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?,
    };
    let Some(source) = source else {
        return Err(ProjectError::RecordNotFound {
            kind: "source message revision",
            id: derived
                .source_revision_id
                .map_or(derived.exchange_id.as_i64(), RevisionId::as_i64),
        });
    };
    let body = derived
        .body
        .as_deref()
        .map(|b| insert_complete_body(&tx, BodyCaptureLayer::SyntheticUnframed, b, path))
        .transpose()?;
    tx.execute(
        "INSERT INTO message_revisions (
             exchange_id, direction, source_revision_id, protocol_version,
             status_code, reason_phrase, fidelity, body_id,
             state, error_category, terminal_reason, recorded_at_ms,
             method, target, applied_by
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'reconstructed', ?7, 'complete', NULL, NULL, ?8, ?9, ?10, ?11)",
        params![
            derived.exchange_id.as_i64(),
            derived.direction.as_str(),
            source,
            &derived.protocol_version,
            derived.status_code.map(i64::from),
            derived.reason_phrase.as_deref(),
            body.map(BodyId::as_i64),
            derived.recorded_at_ms,
            derived.method.as_deref(),
            derived.target.as_deref(),
            &derived.applied_by,
        ],
    )
    .map_err(sql)?;
    let revision = RevisionId::from_raw(tx.last_insert_rowid());
    insert_headers(&tx, revision, &derived.headers, path)?;
    tx.commit().map_err(sql)?;
    Ok(revision)
}

/// Lists exchange summaries produced by one tool, ordered by sequence.
pub(crate) fn list_exchanges_by_source(
    conn: &Connection,
    path: &Path,
    source: &str,
    order: ListOrder,
    limit: Option<usize>,
    cursor_seq: Option<i64>,
    counters: &ReadCounters,
) -> Result<Vec<ExchangeSummary>, ProjectError> {
    let sql = |err| ProjectError::sqlite(path, err);
    bump(&counters.summary_queries, 1);
    let (direction, comparison) = match order {
        ListOrder::Ascending => ("ASC", ">"),
        ListOrder::Descending => ("DESC", "<"),
    };
    let query = format!(
        "{SUMMARY_COLUMNS} WHERE e.source = ?2 AND (?3 IS NULL OR e.seq {comparison} ?3)
         ORDER BY e.seq {direction} LIMIT ?1"
    );
    let limit = limit.map_or(-1, |n| i64::try_from(n).unwrap_or(i64::MAX));
    let snapshot = ReadSnapshot::begin(conn, path)?;
    let mut stmt = conn.prepare(&query).map_err(sql)?;
    let mut rows = stmt
        .query(params![limit, source, cursor_seq])
        .map_err(sql)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(sql)? {
        out.push(parse_exchange_summary_row(row, path)?);
    }
    drop(rows);
    drop(stmt);
    snapshot.finish(path)?;
    bump(&counters.summary_rows, out.len() as u64);
    Ok(out)
}

/// Provenance of one stored exchange.
pub(crate) fn read_exchange_origin(
    conn: &Connection,
    path: &Path,
    exchange_id: ExchangeId,
) -> Result<ExchangeOrigin, ProjectError> {
    conn.query_row(
        "SELECT source, source_ref, origin_exchange_id, scheme FROM exchanges WHERE id = ?1",
        [exchange_id.as_i64()],
        |row| {
            Ok(ExchangeOrigin {
                source: row.get(0)?,
                source_ref: row.get(1)?,
                origin_exchange_id: row.get::<_, Option<i64>>(2)?.map(ExchangeId::from_raw),
                scheme: row.get(3)?,
            })
        },
    )
    .optional()
    .map_err(|err| ProjectError::sqlite(path, err))?
    .ok_or(ProjectError::RecordNotFound {
        kind: "exchange",
        id: exchange_id.as_i64(),
    })
}
