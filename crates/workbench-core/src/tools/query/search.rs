use super::{ReadError, Side, changed_body, check, compile_pattern, encoding_headers, head};
use crate::{
    ExchangeId, ListOrder, ProjectError, ProjectReader,
    body_search::MAX_SEARCH_QUERY_BYTES,
    browse::{BODY_WINDOW_LEN, DEFAULT_PAGE_SIZE},
    net::{
        HeaderList,
        encoding::{MAX_DECODED, decode_body},
    },
};
use regex::bytes::Regex;
use std::{ops::Range, sync::atomic::AtomicBool};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Part {
    Headers,
    Body,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SearchOptions {
    pub regex: bool,
    pub case_sensitive: bool,
    /// None searches both directions.
    pub side: Option<Side>,
    /// None searches both parts. Headers include the start line.
    pub part: Option<Part>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Hit {
    pub exchange_id: ExchangeId,
    pub side: Side,
    pub part: Part,
    /// Byte offset in the decoded body or reconstructed head.
    pub offset: u64,
    pub length: usize,
    /// Lossy UTF-8, with bounded context and at most 160 matched bytes.
    pub snippet: String,
    /// UTF-8 byte range within snippet. Can be shorter than the full match.
    pub highlight: Range<usize>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Progress {
    pub total: usize,
    pub scanned: usize,
    pub body_bytes: u64,
    /// Compressed bodies searched only up to the decoding limit or the point
    /// where they stop decoding.
    pub cut_bodies: usize,
    pub hits: u64,
}

#[derive(Clone, Debug)]
pub enum SearchEvent {
    Hit(Hit),
    Progress(Progress),
}

/// Streaming, non-overlapping, nonempty byte matches. Each search freezes
/// the newest sequence on entry and each body's length at detail read.
/// Body windows have 64 KiB lookahead plus UTF-8 boundary context. Literal
/// searches span windows. Regexes requiring more than 64 KiB of lookahead
/// (including greedy runs) may be shortened or missed at a boundary.
pub struct GlobalSearch {
    options: SearchOptions,
    re: Regex,
}

impl GlobalSearch {
    pub fn new(pattern: &str, options: SearchOptions) -> Result<Self, String> {
        if pattern.is_empty() || pattern.len() > MAX_SEARCH_QUERY_BYTES {
            return Err(format!(
                "expected 1 to {MAX_SEARCH_QUERY_BYTES} search bytes"
            ));
        }
        let pattern = if options.regex {
            pattern.into()
        } else {
            regex::escape(pattern)
        };
        let re = compile_pattern(&pattern, !options.case_sensitive).map_err(|e| e.to_string())?;
        Ok(Self { options, re })
    }

    /// Run on a worker with a dedicated reader. The callback provides back
    /// pressure and can set cancel to stop, even during a single large body.
    /// No transaction stays open across callbacks.
    pub fn run(
        &self,
        reader: &ProjectReader,
        cancel: &AtomicBool,
        mut emit: impl FnMut(SearchEvent),
    ) -> Result<Progress, ReadError> {
        check(cancel)?;
        let (mut rows, total) = reader.read_consistent(|r| -> Result<_, ProjectError> {
            Ok((
                r.list_exchanges(ListOrder::Descending, Some(DEFAULT_PAGE_SIZE), None)?,
                r.exchange_count()?,
            ))
        })?;
        let mut scan = Scan {
            re: &self.re,
            cancel,
            emit: &mut emit,
            progress: Progress {
                total,
                ..Progress::default()
            },
        };
        scan.update()?;
        loop {
            let count = rows.len();
            let cursor = rows.last().map(|s| s.seq);
            for row in rows {
                check(cancel)?;
                let detail = reader.read_exchange(row.id)?;
                for side in [Side::Request, Side::Response] {
                    if self.options.side.is_some_and(|s| s != side) {
                        continue;
                    }
                    let Some(rev) = side.revision(&detail) else {
                        continue;
                    };
                    if self.options.part != Some(Part::Body)
                        && let Some(data) = head(&detail, side, true)
                    {
                        scan.matches(row.id, side, Part::Headers, &data, Window::default())?;
                    }
                    if self.options.part != Some(Part::Headers)
                        && let Some(body) = &rev.body
                    {
                        let headers = encoding_headers(&rev.headers);
                        if headers.is_empty()
                            || !scan.decoded(reader, row.id, side, body, &headers)?
                        {
                            scan.body(reader, row.id, side, body)?;
                        }
                    }
                }
                scan.progress.scanned += 1;
                scan.update()?;
            }
            if count < DEFAULT_PAGE_SIZE || scan.progress.scanned >= total {
                break;
            }
            rows = reader.list_exchanges(ListOrder::Descending, Some(DEFAULT_PAGE_SIZE), cursor)?;
        }
        Ok(scan.progress)
    }
}

struct Scan<'a> {
    re: &'a Regex,
    cancel: &'a AtomicBool,
    emit: &'a mut dyn FnMut(SearchEvent),
    progress: Progress,
}

#[derive(Default)]
struct Window {
    base: u64,
    next: u64,
    /// Defer starts at or beyond this position to the next window.
    boundary: Option<u64>,
}

impl Scan<'_> {
    fn update(&mut self) -> Result<(), ReadError> {
        (self.emit)(SearchEvent::Progress(self.progress));
        check(self.cancel)
    }

    /// Searches a compressed body as text. Offsets count decoded bytes.
    /// Returns false if it does not decode, to search it as stored.
    fn decoded(
        &mut self,
        reader: &ProjectReader,
        id: ExchangeId,
        side: Side,
        body: &crate::BodyMeta,
        headers: &HeaderList,
    ) -> Result<bool, ReadError> {
        if body.committed_len > MAX_DECODED as u64 {
            return Ok(false);
        }
        let mut data = Vec::new();
        while (data.len() as u64) < body.committed_len {
            check(self.cancel)?;
            let n = (body.committed_len as usize - data.len()).min(BODY_WINDOW_LEN);
            let range = reader.read_body_range(body.id, data.len() as u64, n)?;
            if range.bytes.len() != n {
                return Err(changed_body());
            }
            data.extend(range.bytes);
        }
        let Some(text) = decode_body(headers, &data) else {
            return Ok(false);
        };
        self.progress.body_bytes += body.committed_len;
        self.update()?;
        self.progress.cut_bodies += usize::from(!text.complete);
        // The end of a cut body is not where the text ends.
        let window = Window {
            boundary: (!text.complete).then_some(u64::MAX),
            ..Window::default()
        };
        self.matches(id, side, Part::Body, &text.bytes, window)?;
        Ok(true)
    }

    fn body(
        &mut self,
        reader: &ProjectReader,
        id: ExchangeId,
        side: Side,
        body: &crate::BodyMeta,
    ) -> Result<(), ReadError> {
        const STEP: u64 = BODY_WINDOW_LEN as u64;
        let mut data = Vec::new();
        let mut base = 0;
        let mut next = 0;
        let mut start = 0;
        let mut end = 0;
        loop {
            let through = (start + 2 * STEP + 4).min(body.committed_len);
            while end < through {
                check(self.cancel)?;
                let n = (through - end).min(STEP) as usize;
                let range = reader.read_body_range(body.id, end, n)?;
                if range.bytes.len() != n {
                    return Err(changed_body());
                }
                data.extend(range.bytes);
                end += n as u64;
                self.progress.body_bytes += n as u64;
                self.update()?;
            }
            let boundary = (end < body.committed_len).then_some(start + STEP);
            next = self.matches(
                id,
                side,
                Part::Body,
                &data,
                Window {
                    base,
                    next,
                    boundary,
                },
            )?;
            let Some(b) = boundary else {
                break;
            };
            start = b;
            next = next.max(start);
            // Retain context for start anchors, word boundaries and snippets.
            let keep = start - 48;
            data.drain(..(keep - base) as usize);
            base = keep;
        }
        Ok(())
    }

    fn matches(
        &mut self,
        id: ExchangeId,
        side: Side,
        part: Part,
        data: &[u8],
        window: Window,
    ) -> Result<u64, ReadError> {
        let mut from = (window.next - window.base) as usize;
        while from < data.len() {
            check(self.cancel)?;
            let Some(m) = self.re.find_at(data, from) else {
                break;
            };
            let offset = window.base + m.start() as u64;
            // Never report a match relying on an artificial end-of-input
            // (e.g. a greedy expression ending in $ on a non-final window).
            if window
                .boundary
                .is_some_and(|end| offset >= end || m.end() == data.len())
            {
                break;
            }
            if m.is_empty() {
                from = m.end() + 1;
                continue;
            }
            from = m.end();
            let mut snippet =
                String::from_utf8_lossy(&data[m.start().saturating_sub(48)..m.start()])
                    .into_owned();
            let start = snippet.len();
            let end = m.end().min(m.start() + 160);
            snippet.push_str(&String::from_utf8_lossy(&data[m.start()..end]));
            let highlight = start..snippet.len();
            if end < m.end() {
                snippet.push('…');
            }
            snippet.push_str(&String::from_utf8_lossy(
                &data[m.end()..data.len().min(m.end() + 48)],
            ));
            self.progress.hits += 1;
            (self.emit)(SearchEvent::Hit(Hit {
                exchange_id: id,
                side,
                part,
                offset,
                length: m.len(),
                snippet,
                highlight,
            }));
            check(self.cancel)?;
        }
        Ok(window.base + from as u64)
    }
}
