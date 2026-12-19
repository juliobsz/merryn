use std::sync::atomic::AtomicBool;

use regex::bytes::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use super::{ExchangeView, ReadError, Side, check, compile_pattern, raw, target};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    pub extract: Extract,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Extract {
    Header {
        side: Side,
        name: String,
    },
    /// Capture group zero selects the entire match on a reconstructed message.
    Regex {
        side: Side,
        pattern: String,
        group: usize,
    },
    Json {
        side: Side,
        pointer: String,
    },
    QueryParam {
        name: String,
    },
    /// Request Cookie or response Set-Cookie.
    Cookie {
        side: Side,
        name: String,
    },
    Length {
        side: Side,
    },
    Words {
        side: Side,
    },
    Time,
}

/// Compile once for the current column configuration. Results are scoped
/// to one [ColumnRow] to avoid retaining sensitive values across projects,
/// capture updates or edits to definitions.
pub struct Columns(Vec<(Column, Option<Regex>)>);

impl Columns {
    pub fn compile(columns: Vec<Column>) -> Result<Self, String> {
        let mut compiled = Vec::new();
        for column in columns {
            if column.name.trim().is_empty() {
                return Err("empty column name".into());
            }
            let re = match &column.extract {
                Extract::Regex { pattern, group, .. } => {
                    let re = compile_pattern(pattern, false).map_err(|e| e.to_string())?;
                    if *group >= re.captures_len() {
                        return Err(format!("missing capture group {group}"));
                    }
                    Some(re)
                }
                Extract::Json { pointer, .. } if !valid_pointer(pointer) => {
                    return Err("invalid JSON pointer".into());
                }
                Extract::Header { name, .. }
                    if http::HeaderName::from_bytes(name.as_bytes()).is_err() =>
                {
                    return Err("invalid header name".into());
                }
                _ => None,
            };
            compiled.push((column, re));
        }
        Ok(Self(compiled))
    }

    pub fn row<'a>(
        &'a self,
        view: &'a mut dyn ExchangeView,
        body_limit: usize,
        cancel: &'a AtomicBool,
    ) -> ColumnRow<'a> {
        ColumnRow {
            columns: self,
            view,
            body_limit,
            cancel,
            values: vec![None; self.0.len()],
            json: Default::default(),
            messages: Default::default(),
        }
    }
}

fn valid_pointer(pointer: &str) -> bool {
    (pointer.is_empty() || pointer.starts_with('/'))
        && pointer
            .split('~')
            .skip(1)
            .all(|s| s.starts_with(['0', '1']))
}

pub struct ColumnRow<'a> {
    columns: &'a Columns,
    view: &'a mut dyn ExchangeView,
    body_limit: usize,
    cancel: &'a AtomicBool,
    values: Vec<Option<Option<String>>>,
    json: [Option<Option<Json>>; 2],
    messages: [Option<Vec<u8>>; 2],
}

impl ColumnRow<'_> {
    /// Returns None for missing data, invalid JSON or an unknown index.
    /// Successful extractions and misses are both cached.
    pub fn value(&mut self, index: usize) -> Result<Option<&str>, ReadError> {
        check(self.cancel)?;
        let Some((column, re)) = self.columns.0.get(index) else {
            return Ok(None);
        };
        if self.values[index].is_none() {
            let value = self.extract(&column.extract, re.as_ref())?;
            check(self.cancel)?;
            self.values[index] = Some(value);
        }
        Ok(self.values[index].as_ref().and_then(|v| v.as_deref()))
    }

    fn extract(
        &mut self,
        extract: &Extract,
        re: Option<&Regex>,
    ) -> Result<Option<String>, ReadError> {
        let result = match extract {
            Extract::Time => self.view.summary().duration_ms.map(|n| n.to_string()),
            Extract::QueryParam { name } => {
                let query = target(&self.view.summary().path).1;
                url::form_urlencoded::parse(query.as_bytes())
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.into_owned())
            }
            Extract::Header { side, name } => side.revision(self.view.detail()?).and_then(|r| {
                r.headers
                    .iter()
                    .find(|h| h.name.eq_ignore_ascii_case(name))
                    .map(|h| String::from_utf8_lossy(&h.value).into_owned())
            }),
            Extract::Cookie { side, name } => {
                let header = match side {
                    Side::Request => "cookie",
                    Side::Response => "set-cookie",
                };
                side.revision(self.view.detail()?).and_then(|r| {
                    r.headers
                        .iter()
                        .filter(|h| h.name.eq_ignore_ascii_case(header))
                        .find_map(|h| {
                            let s = String::from_utf8_lossy(&h.value);
                            let count = if *side == Side::Request {
                                usize::MAX
                            } else {
                                1
                            };
                            s.split(';').take(count).find_map(|pair| {
                                let (k, v) = pair.split_once('=')?;
                                (k.trim() == name).then(|| v.trim().to_owned())
                            })
                        })
                })
            }
            Extract::Length { side } => side
                .revision(self.view.detail()?)
                .map(|r| r.body.as_ref().map_or(0, |b| b.committed_len).to_string()),
            Extract::Words { side } => {
                if side.revision(self.view.detail()?).is_none() {
                    return Ok(None);
                }
                let bytes = self.view.body(*side, self.body_limit, self.cancel)?;
                Some(
                    String::from_utf8_lossy(bytes)
                        .split_whitespace()
                        .count()
                        .to_string(),
                )
            }
            Extract::Json { side, pointer } => {
                let slot = &mut self.json[*side as usize];
                if slot.is_none() {
                    let bytes = self.view.body(*side, self.body_limit, self.cancel)?;
                    *slot = Some(serde_json::from_slice(bytes).ok());
                }
                slot.as_ref()
                    .and_then(Option::as_ref)
                    .and_then(|doc| doc.pointer(pointer))
                    .map(|v| match v {
                        Json::String(s) => s.clone(),
                        _ => v.to_string(),
                    })
            }
            Extract::Regex { side, group, .. } => {
                let slot = &mut self.messages[*side as usize];
                if slot.is_none() {
                    *slot = raw(self.view, *side, self.body_limit, self.cancel)?;
                }
                slot.as_ref()
                    .and_then(|data| re?.captures(data)?.get(*group))
                    .map(|m| String::from_utf8_lossy(m.as_bytes()).into_owned())
            }
        };
        Ok(result)
    }
}
