//! FIFO retention and borrowed, stable views over result summaries.

use std::{
    cmp::Ordering,
    collections::{BTreeSet, VecDeque},
    io::{self, Write},
};

use serde::{Deserialize, Serialize};

use super::ResultRow;
use crate::export::csv_text_field;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Column {
    ExchangeId,
    Status,
    Length,
    Words,
    Lines,
    Elapsed,
    ContentType,
    Location,
    Extracted(String),
    Grep(String),
    Reflected,
    Anomaly,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sort {
    pub column: Column,
    pub descending: bool,
}

impl Sort {
    fn compare(&self, a: &ResultRow, b: &ResultRow) -> Ordering {
        let (a, b) = if self.descending { (b, a) } else { (a, b) };
        match &self.column {
            Column::ExchangeId => a.exchange_id.cmp(&b.exchange_id),
            Column::Status => a.status.cmp(&b.status),
            Column::Length => a.length.cmp(&b.length),
            Column::Words => a.words.cmp(&b.words),
            Column::Lines => a.lines.cmp(&b.lines),
            Column::Elapsed => a.elapsed.cmp(&b.elapsed),
            Column::ContentType => a.content_type.cmp(&b.content_type),
            Column::Location => a.location.cmp(&b.location),
            Column::Extracted(name) => a.extracted.get(name).cmp(&b.extracted.get(name)),
            Column::Grep(name) => a.grep.get(name).cmp(&b.grep.get(name)),
            Column::Reflected => a.reflected.cmp(&b.reflected),
            Column::Anomaly => a.anomaly.cmp(&b.anomaly),
        }
    }
}

/// All specified predicates must match. Text search is a literal substring
/// across extracted values, media type and redirect location.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultFilter {
    pub status: Option<u16>,
    pub min_length: Option<usize>,
    pub max_length: Option<usize>,
    pub min_anomaly: Option<u8>,
    pub reflected: Option<bool>,
    pub grep: Option<(String, bool)>,
    pub contains: Option<String>,
}

impl ResultFilter {
    pub fn matches(&self, row: &ResultRow) -> bool {
        self.status.is_none_or(|s| row.status == s)
            && self.min_length.is_none_or(|n| row.length >= n)
            && self.max_length.is_none_or(|n| row.length <= n)
            && self
                .min_anomaly
                .is_none_or(|n| row.anomaly.is_some_and(|score| score >= n))
            && self.reflected.is_none_or(|b| row.reflected == b)
            && self
                .grep
                .as_ref()
                .is_none_or(|(name, flag)| row.grep.get(name) == Some(flag))
            && self.contains.as_ref().is_none_or(|s| {
                s.is_empty()
                    || row
                        .extracted
                        .values()
                        .flatten()
                        .chain(row.location.iter())
                        .chain(row.content_type.iter())
                        .any(|cell| cell.contains(s))
            })
    }
}

/// Retains at most the last `capacity` rows, regardless of the current view.
#[derive(Debug)]
pub struct ResultStore {
    capacity: usize,
    rows: VecDeque<ResultRow>,
}

impl ResultStore {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            rows: VecDeque::new(),
        }
    }

    /// Returns the evicted row, or the input if retention is disabled.
    pub fn push(&mut self, row: ResultRow) -> Option<ResultRow> {
        if self.capacity == 0 {
            return Some(row);
        }
        let evicted = if self.rows.len() == self.capacity {
            self.rows.pop_front()
        } else {
            None
        };
        self.rows.push_back(row);
        evicted
    }

    pub fn view(&self, filter: &ResultFilter, sort: Option<&Sort>) -> ResultView<'_> {
        let mut rows: Vec<_> = self.rows.iter().filter(|row| filter.matches(row)).collect();
        if let Some(sort) = sort {
            rows.sort_by(|a, b| sort.compare(a, b));
        }
        ResultView { rows }
    }
}

/// Export uses exactly the visible rows and order. The underlying data stays
/// in insertion order. Both formats write directly to the supplied writer.
pub struct ResultView<'a> {
    pub rows: Vec<&'a ResultRow>,
}

impl ResultView<'_> {
    pub fn write_json(&self, writer: impl Write) -> serde_json::Result<()> {
        serde_json::to_writer(writer, &self.rows)
    }

    /// Named columns are the sorted union across the selection. Text cells
    /// are spreadsheet-escaped. Use JSON for lossless null/empty distinction.
    pub fn write_csv(&self, mut writer: impl Write) -> io::Result<()> {
        let extracted: BTreeSet<_> = self.rows.iter().flat_map(|r| r.extracted.keys()).collect();
        let grep: BTreeSet<_> = self.rows.iter().flat_map(|r| r.grep.keys()).collect();
        write!(
            writer,
            "exchange_id,status,length,words,lines,elapsed_us,content_type,location,reflected,anomaly"
        )?;
        for name in &extracted {
            write!(writer, ",{}", csv_text_field(&format!("extract.{name}")))?;
        }
        for name in &grep {
            write!(writer, ",{}", csv_text_field(&format!("grep.{name}")))?;
        }
        write!(writer, "\r\n")?;
        for row in &self.rows {
            write!(
                writer,
                "{},{},{},{},{},{},{},{},{},{}",
                row.exchange_id.map(|n| n.to_string()).unwrap_or_default(),
                row.status,
                row.length,
                row.words,
                row.lines,
                row.elapsed.as_micros(),
                csv_text_field(row.content_type.as_deref().unwrap_or_default()),
                csv_text_field(row.location.as_deref().unwrap_or_default()),
                row.reflected,
                row.anomaly.map(|n| n.to_string()).unwrap_or_default()
            )?;
            for &name in &extracted {
                let value = row
                    .extracted
                    .get(name)
                    .and_then(Option::as_deref)
                    .unwrap_or_default();
                write!(writer, ",{}", csv_text_field(value))?;
            }
            for &name in &grep {
                write!(writer, ",")?;
                if let Some(value) = row.grep.get(name) {
                    write!(writer, "{value}")?;
                }
            }
            write!(writer, "\r\n")?;
        }
        Ok(())
    }
}
