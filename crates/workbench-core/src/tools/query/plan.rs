use std::sync::atomic::AtomicBool;

use super::{
    ExchangeView, Expr, Field, Op, Predicate, QueryError, ReadError, ReaderView, Value, check,
    evaluate, resolve,
};
use crate::{
    ExchangeId, ExchangeSummary, ProjectError, ProjectReader, ScopeRules, browse::DEFAULT_PAGE_SIZE,
};
use rusqlite::{Connection, OpenFlags, params_from_iter, types::Value as SqlValue};

/// A compiled filter, with all preset references expanded and regexes compiled.
#[derive(Clone, Debug)]
pub struct Query(Expr);

/// Use with FROM exchanges e. Bind in order. The residual is evaluated only
/// on matching rows. A missing residual means SQL alone is exact.
#[derive(Debug)]
pub struct Plan {
    pub where_sql: String,
    pub params: Vec<SqlValue>,
    residual: Option<Expr>,
}

impl Plan {
    pub fn residual(&self) -> Option<&Expr> {
        self.residual.as_ref()
    }
    pub fn matches_residual(
        &self,
        view: &mut dyn ExchangeView,
        body_limit: usize,
        cancel: &AtomicBool,
    ) -> Result<bool, ReadError> {
        check(cancel)?;
        match &self.residual {
            Some(expr) => evaluate(expr, view, body_limit, cancel),
            None => Ok(true),
        }
    }
}

impl Query {
    pub fn compile(input: &str) -> Result<Self, QueryError> {
        Self::with_presets(input, |_| None)
    }
    pub fn with_presets(
        input: &str,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, QueryError> {
        resolve(input, Some(&lookup)).map(Self)
    }
    pub fn expression(&self) -> &Expr {
        &self.0
    }
    pub fn matches(
        &self,
        view: &mut dyn ExchangeView,
        body_limit: usize,
        cancel: &AtomicBool,
    ) -> Result<bool, ReadError> {
        evaluate(&self.0, view, body_limit, cancel)
    }
    fn any(&self, test: &dyn Fn(&Expr) -> bool) -> bool {
        fn walk(expr: &Expr, test: &dyn Fn(&Expr) -> bool) -> bool {
            match expr {
                Expr::And(xs) | Expr::Or(xs) => xs.iter().any(|x| walk(x, test)),
                Expr::Not(x) => walk(x, test),
                leaf => test(leaf),
            }
        }
        walk(&self.0, test)
    }
    /// Whether a term depends on the request's body.
    pub(crate) fn reads_request_body(&self) -> bool {
        self.any(&|e| match e {
            Expr::Compare(p) => matches!(
                p.field,
                Field::RequestBody | Field::RequestRaw | Field::RequestLen
            ),
            _ => matches!(e, Expr::Anywhere(_)),
        })
    }
    /// Whether a term needs a request, or the exchange it belongs to.
    pub(crate) fn reads_request(&self) -> bool {
        self.any(&|e| match e {
            Expr::Compare(p) => !matches!(
                p.field,
                Field::Status
                    | Field::Mime
                    | Field::RespHeader(_)
                    | Field::ResponseLen
                    | Field::ResponseBody
                    | Field::ResponseRaw
            ),
            _ => false,
        })
    }
    pub fn plan(&self, has_source: bool) -> Plan {
        let mut params = Vec::new();
        let (sql, residual) = split(&self.0, has_source, &mut params);
        Plan {
            where_sql: sql.unwrap_or_else(|| "1".into()),
            params,
            residual,
        }
    }
}

// Match the expression index idx_exchanges_host_seq, including IPv6 brackets.
const HOST: &str = "(CASE
    WHEN substr(e.authority, 1, 1) = '[' AND instr(e.authority, ']') > 0
        THEN substr(e.authority, 1, instr(e.authority, ']'))
    WHEN instr(e.authority, ':') > 0 THEN substr(e.authority, 1, instr(e.authority, ':') - 1)
    ELSE e.authority END COLLATE NOCASE)";

fn comparison(p: &Predicate, has_source: bool, params: &mut Vec<SqlValue>) -> Option<String> {
    let col = match p.field {
        Field::Method => "e.method",
        Field::Host => HOST,
        Field::Status => "e.status_code",
        Field::Id => "e.id",
        Field::Time => "e.duration_ms",
        Field::State => "e.state",
        Field::Source if has_source => "e.source",
        Field::Source => "NULL",
        Field::Path => "substr(e.path,1,min(instr(e.path||'?', '?'),instr(e.path||'#', '#'))-1)",
        Field::Note => "(SELECT note FROM exchange_annotations WHERE exchange_id=e.id)",
        Field::Color => "(SELECT color FROM exchange_annotations WHERE exchange_id=e.id)",
        Field::RequestLen => {
            "(SELECT coalesce(b.committed_len,0) FROM message_revisions r LEFT JOIN bodies b ON b.id=r.body_id WHERE r.exchange_id=e.id AND r.direction='request' AND r.source_revision_id IS NULL)"
        }
        Field::ResponseLen => {
            "(SELECT coalesce(b.committed_len,0) FROM message_revisions r LEFT JOIN bodies b ON b.id=r.body_id WHERE r.exchange_id=e.id AND r.direction='response' AND r.source_revision_id IS NULL)"
        }
        _ => return None,
    };
    let sql = match p.op {
        Op::Cont | Op::Ncont if p.field == Field::Host => {
            format!("instr(lower({col}), lower(?)) > 0")
        }
        Op::Cont | Op::Ncont => format!("instr({col}, ?) > 0"),
        _ => {
            let op = match p.op {
                Op::Eq | Op::Ne => "=",
                Op::Gt => ">",
                Op::Gte => ">=",
                Op::Lt => "<",
                Op::Lte => "<=",
                _ => return None,
            };
            format!("{col} {op} ?")
        }
    };
    params.push(match &p.value {
        Value::Text(s) => SqlValue::Text(s.clone()),
        Value::Number(n) => SqlValue::Integer(*n),
    });
    Some(if p.op.negative() {
        format!("({sql}) IS NOT TRUE")
    } else {
        sql
    })
}

// For each node compute a necessary SQL condition and the remaining work.
// Pushing one arm of OR, or negating an inexact condition, loses valid rows.
// Roll back bindings whenever we discard a speculative condition.
fn split(expr: &Expr, source: bool, params: &mut Vec<SqlValue>) -> (Option<String>, Option<Expr>) {
    let start = params.len();
    match expr {
        Expr::Compare(p) => {
            if let Some(sql) = comparison(p, source, params) {
                return (Some(sql), None);
            }
        }
        Expr::Not(x) => {
            if let (Some(sql), None) = split(x, source, params) {
                return (Some(format!("({sql}) IS NOT TRUE")), None);
            }
        }
        Expr::And(xs) | Expr::Or(xs) => {
            let and = matches!(expr, Expr::And(_));
            let mut clauses = Vec::new();
            let mut rest = Vec::new();
            for x in xs {
                let (sql, residual) = split(x, source, params);
                if let Some(s) = sql {
                    clauses.push(s);
                }
                if let Some(r) = residual {
                    rest.push(r);
                }
            }
            if and || clauses.len() == xs.len() {
                let sql = (!clauses.is_empty())
                    .then(|| format!("({})", clauses.join(if and { " AND " } else { " OR " })));
                let residual = match rest.len() {
                    0 => None,
                    _ if !and => Some(expr.clone()),
                    1 => rest.pop(),
                    _ => Some(Expr::And(rest)),
                };
                return (sql, residual);
            }
        }
        Expr::Anywhere(_) | Expr::Preset(_) => {}
    }
    params.truncate(start);
    (None, Some(expr.clone()))
}

#[derive(Debug, Default)]
pub struct Page {
    pub rows: Vec<ExchangeSummary>,
    /// Exclusive keyset cursor, None when exhausted. A full page can be
    /// followed by an empty page.
    pub next_before: Option<i64>,
}

impl Query {
    /// Newest first. Candidate SQL uses a short-lived read-only connection
    /// because ProjectReader exposes no custom WHERE facility. Check project
    /// identity before looking up IDs. Each batch of residual reads shares a
    /// reader snapshot. Active rows can advance between the two snapshots.
    pub fn page(
        &self,
        reader: &ProjectReader,
        before: Option<i64>,
        limit: usize,
        body_limit: usize,
        cancel: &AtomicBool,
    ) -> Result<Page, ReadError> {
        check(cancel)?;
        if limit == 0 {
            return Ok(Page::default());
        }
        let info = reader.info();
        let db_error = |source| ProjectError::Storage {
            path: info.path.clone(),
            source,
        };
        let db = Connection::open_with_flags(
            &info.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(db_error)?;
        let same: bool = db
            .query_row(
                "SELECT project_id=? FROM project WHERE singleton=1",
                [info.id.as_str()],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if !same {
            return Err(ProjectError::ProjectChanged {
                expected: info.id.clone(),
            }
            .into());
        }
        let has_source: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('exchanges') WHERE name='source')",
                [],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        let plan = self.plan(has_source);
        let source = if has_source { "e.source" } else { "NULL" };
        let sql = format!(
            "SELECT e.id,e.seq,{source} FROM exchanges e WHERE {} AND e.seq < ? ORDER BY e.seq DESC LIMIT ?",
            plan.where_sql
        );
        let mut stmt = db.prepare(&sql).map_err(db_error)?;
        let scopes = ScopeRules::new(reader.scope_rules()?);
        let mut cursor = before.unwrap_or(i64::MAX);
        let mut page = Page::default();
        loop {
            check(cancel)?;
            let batch = (limit - page.rows.len()).clamp(16, DEFAULT_PAGE_SIZE);
            let args = [SqlValue::Integer(cursor), SqlValue::Integer(batch as i64)];
            let candidates = stmt
                .query_map(params_from_iter(plan.params.iter().chain(&args)), |r| {
                    Ok((
                        ExchangeId::from_raw(r.get(0)?),
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            let Some(last) = candidates.last() else {
                return Ok(page);
            };
            cursor = last.1;
            let ids: Vec<_> = candidates.iter().map(|c| c.0).collect();
            reader.read_consistent(|reader| -> Result<(), ReadError> {
                let summaries = reader.read_exchange_summaries(&ids)?;
                if summaries.len() != ids.len() {
                    return Err(ProjectError::InvalidState {
                        reason: "query candidate disappeared",
                    }
                    .into());
                }
                for (s, (_, _, source)) in summaries.into_iter().zip(&candidates) {
                    check(cancel)?;
                    let mut view = ReaderView::new(reader, &s, &scopes, source.as_deref());
                    if plan.matches_residual(&mut view, body_limit, cancel)? {
                        page.rows.push(s);
                        if page.rows.len() == limit {
                            break;
                        }
                    }
                }
                Ok(())
            })?;
            if page.rows.len() == limit {
                page.next_before = page.rows.last().map(|s| s.seq);
                return Ok(page);
            }
            if candidates.len() < batch {
                return Ok(page);
            }
        }
    }
}
