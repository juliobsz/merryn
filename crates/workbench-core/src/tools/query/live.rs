//! Filters on messages that are still in the proxy pipeline, for intercept
//! and match & replace conditions. Nothing is read from storage.

use std::sync::atomic::AtomicBool;

use super::{DEFAULT_BODY_LIMIT, ExchangeView, Query, ReadError, Side, encoding_headers};
use crate::engine::HookContext;
use crate::net::{HeaderList, ParsedRequest, ParsedResponse, encoding::decode_body};
use crate::project::{
    BodyCaptureLayer, BodyCompleteness, BodyId, BodyMeta, ExchangeDetail, ExchangeId,
    ExchangeState, ExchangeSummary, HeaderFidelity, HeaderField, MessageDirection, MessageRevision,
    MessageState, RevisionId,
};
use crate::{ScopeLabel, ScopeRules};

/// One exchange as the hooks see it: the request, and the response once it
/// has arrived. Response fields do not match a request that is still held.
pub struct LiveView<'a> {
    detail: ExchangeDetail,
    bodies: [&'a [u8]; 2],
    /// Decoded bodies, once a filter asks. The inner `None` means the bytes
    /// are matched as sent.
    decoded: [Option<Option<Vec<u8>>>; 2],
    scope: ScopeLabel,
}

fn revision(
    exchange_id: ExchangeId,
    direction: MessageDirection,
    version: &str,
    headers: &HeaderList,
    body: &[u8],
) -> MessageRevision {
    let raw = match direction {
        MessageDirection::Request => 1,
        MessageDirection::Response => 2,
    };
    MessageRevision {
        id: RevisionId::from_raw(raw),
        exchange_id,
        direction,
        source_revision_id: None,
        protocol_version: version.to_string(),
        status_code: None,
        reason_phrase: None,
        fidelity: HeaderFidelity::ParsedFields,
        headers: headers
            .iter()
            .map(|(name, value)| HeaderField::new(name, value.as_bytes().to_vec()))
            .collect(),
        body: Some(BodyMeta {
            id: BodyId::from_raw(raw),
            capture_layer: BodyCaptureLayer::SyntheticUnframed,
            committed_len: body.len() as u64,
            expected_len: Some(body.len() as u64),
            completeness: BodyCompleteness::Complete,
            terminal_reason: None,
            chunk_limit: 0,
        }),
        state: MessageState::Complete,
        error_category: None,
        terminal_reason: None,
        recorded_at_ms: 0,
        method: None,
        target: None,
        applied_by: None,
    }
}

impl<'a> LiveView<'a> {
    /// `ctx` supplies the exchange, scheme and upstream authority; without
    /// it (rule previews) the authority is the request's `Host`.
    pub fn new(
        ctx: Option<&HookContext>,
        request: Option<&'a ParsedRequest>,
        response: Option<&'a ParsedResponse>,
        scope: &ScopeRules,
    ) -> Self {
        let id = ctx.map_or(ExchangeId::from_raw(0), |c| c.exchange_id);
        // Spelled as in history: IPv6 bracketed, default ports omitted.
        let authority = match ctx {
            Some(c) => {
                let host = if c.host.contains(':') && !c.host.starts_with('[') {
                    format!("[{}]", c.host)
                } else {
                    c.host.clone()
                };
                match (c.scheme, c.port) {
                    ("http", 80) | ("https", 443) => host,
                    (_, port) => format!("{host}:{port}"),
                }
            }
            None => request
                .and_then(ParsedRequest::host)
                .unwrap_or_default()
                .to_string(),
        };
        let empty = HeaderList::default();
        let summary = ExchangeSummary {
            id,
            seq: id.as_i64(),
            connection_id: None,
            stream_id: None,
            method: request.map(|r| r.method.clone()).unwrap_or_default(),
            authority,
            path: request
                .map(|r| r.origin_form().to_string())
                .unwrap_or_default(),
            status_code: response.map(|r| r.status),
            started_at_ms: 0,
            ended_at_ms: None,
            duration_ms: None,
            state: ExchangeState::Active,
            error_category: None,
            terminal_reason: None,
            has_response: response.is_some(),
            source: "proxy".into(),
            scheme: ctx.map(|c| c.scheme.to_string()),
        };
        let scope = scope.classify_summary(&summary);
        let request_body = request.map_or(&[][..], |r| &r.body);
        let response_body = response.map_or(&[][..], |r| &r.body);
        Self {
            detail: ExchangeDetail {
                summary,
                request: revision(
                    id,
                    MessageDirection::Request,
                    request.map_or("HTTP/1.1", |r| &r.version),
                    request.map_or(&empty, |r| &r.headers),
                    request_body,
                ),
                response: response.map(|r| MessageRevision {
                    status_code: Some(r.status),
                    reason_phrase: Some(r.reason.clone()),
                    ..revision(
                        id,
                        MessageDirection::Response,
                        &r.version,
                        &r.headers,
                        response_body,
                    )
                }),
            },
            bodies: [request_body, response_body],
            decoded: [None, None],
            scope,
        }
    }
}

impl ExchangeView for LiveView<'_> {
    fn summary(&self) -> &ExchangeSummary {
        &self.detail.summary
    }
    fn source(&self) -> Option<&str> {
        Some("proxy")
    }
    fn scope(&self) -> ScopeLabel {
        self.scope
    }
    fn detail(&mut self) -> Result<&ExchangeDetail, ReadError> {
        Ok(&self.detail)
    }
    fn body(&mut self, side: Side, limit: usize, _: &AtomicBool) -> Result<&[u8], ReadError> {
        let stored = self.bodies[side as usize];
        let revision = side.revision(&self.detail);
        let body = self.decoded[side as usize]
            .get_or_insert_with(|| {
                let headers = encoding_headers(&revision?.headers);
                decode_body(&headers, stored).map(|d| d.bytes)
            })
            .as_deref()
            .unwrap_or(stored);
        Ok(&body[..body.len().min(limit)])
    }
}

impl Query {
    /// Whether a message in the proxy pipeline matches this filter.
    pub fn matches_live(&self, mut view: LiveView<'_>) -> bool {
        self.matches(&mut view, DEFAULT_BODY_LIMIT, &AtomicBool::new(false))
            .unwrap_or(false)
    }
}
