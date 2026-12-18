//! Byte-preserving editing of a single HTTP/1.x fixture.

use std::{fmt, ops::Range};

use serde::{Deserialize, Serialize};

use crate::net::{ParseError, ParsedRequest, Target};

#[derive(Deserialize, Serialize)]
#[serde(remote = "Target")]
struct TargetDef {
    host: String,
    port: u16,
    tls: bool,
    sni: Option<String>,
}

/// The original editor buffer. Paired § characters delimit editable fields.
/// A backslash quotes a literal §. Immediately before a marker, each pair of
/// backslashes represents a single literal backslash. Elsewhere they are raw.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestTemplate {
    #[serde(with = "TargetDef")]
    pub target: Target,
    pub raw: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    /// Half-open byte range in the editor buffer, excluding both markers.
    pub range: Range<usize>,
    /// Corresponding byte range in the request with all markers cleared.
    pub cleared_range: Range<usize>,
    /// Unescaped bytes of the marked field.
    pub default: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TemplateError {
    UnclosedMarker(usize),
    MissingPosition(usize),
    InvalidRequest(ParseError),
    MissingSeparator,
    FoldedLength,
}

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnclosedMarker(i) => write!(f, "unclosed marker at byte {i}"),
            Self::MissingPosition(i) => write!(f, "no field at index {i}"),
            Self::InvalidRequest(e) => e.fmt(f),
            Self::MissingSeparator => write!(f, "missing blank line after headers"),
            Self::FoldedLength => write!(f, "cannot safely edit a folded Content-Length"),
        }
    }
}

impl std::error::Error for TemplateError {}

const MARK: &[u8] = "§".as_bytes();

impl RequestTemplate {
    pub fn positions(&self) -> Result<Vec<Position>, TemplateError> {
        self.parse().map(|(_, positions)| positions)
    }

    /// Removes markup without changing any HTTP framing.
    pub fn clear_markers(&self) -> Result<Vec<u8>, TemplateError> {
        self.parse().map(|(raw, _)| raw)
    }

    /// Renders a single local edit by zero-based field index. Other fields
    /// retain their defaults. New bytes are literal, including any § characters.
    /// Pass `None` to preview all defaults.
    pub fn render(
        &self,
        edit: Option<(usize, &[u8])>,
        fix_length: bool,
    ) -> Result<Vec<u8>, TemplateError> {
        let (mut raw, positions) = self.parse()?;
        if let Some((index, bytes)) = edit {
            let position = positions
                .get(index)
                .ok_or(TemplateError::MissingPosition(index))?;
            raw.splice(position.cleared_range.clone(), bytes.iter().copied());
        }
        if fix_length {
            fix_content_length(&mut raw)?;
        }
        Ok(raw)
    }

    fn parse(&self) -> Result<(Vec<u8>, Vec<Position>), TemplateError> {
        let raw = &self.raw;
        let mut out = Vec::with_capacity(raw.len());
        let mut positions = Vec::new();
        let mut open = None;
        let mut i = 0;
        while i < raw.len() {
            let start = i;
            while raw.get(i) == Some(&b'\\') {
                i += 1;
            }
            if raw[i..].starts_with(MARK) {
                let count = i - start;
                out.extend(std::iter::repeat_n(b'\\', count / 2));
                if count % 2 == 1 {
                    out.extend_from_slice(MARK);
                } else if let Some((source, offset)) = open.take() {
                    positions.push(Position {
                        range: source + MARK.len()..i,
                        cleared_range: offset..out.len(),
                        default: out[offset..].to_vec(),
                    });
                } else {
                    open = Some((i, out.len()));
                }
                i += MARK.len();
            } else {
                i = (i + 1).min(raw.len());
                out.extend_from_slice(&raw[start..i]);
            }
        }
        if let Some((i, _)) = open {
            return Err(TemplateError::UnclosedMarker(i));
        }
        Ok((out, positions))
    }
}

// ParsedRequest normalizes spacing and line endings on serialization. Use its
// interpretation of framing but only patch the original length value spans.
fn fix_content_length(raw: &mut Vec<u8>) -> Result<(), TemplateError> {
    let request = ParsedRequest::parse(raw).map_err(TemplateError::InvalidRequest)?;
    if request.headers.get("transfer-encoding").is_some() {
        return Ok(());
    }
    let mut offset = 0;
    let mut lengths = vec![];
    let mut after_length = false;
    let mut started = false;
    let mut separator = None;
    for line in raw.split_inclusive(|&b| b == b'\n') {
        let start = offset;
        offset += line.len();
        let Some(content) = line.strip_suffix(b"\n") else {
            break;
        };
        let content = content.strip_suffix(b"\r").unwrap_or(content);
        if !started {
            started = !content.is_empty();
            continue;
        }
        if content.is_empty() {
            separator = Some(start..offset);
            break;
        }
        if content.starts_with(b" ") || content.starts_with(b"\t") {
            if after_length {
                return Err(TemplateError::FoldedLength);
            }
            continue;
        }
        after_length = false;
        if let Some(colon) = content.iter().position(|&b| b == b':')
            && content[..colon]
                .trim_ascii_end()
                .eq_ignore_ascii_case(b"content-length")
        {
            let value = &content[colon + 1..];
            let from = start + content.len() - value.trim_ascii_start().len();
            lengths.push(from..from + value.trim_ascii().len());
            after_length = true;
        }
    }
    let separator = separator.ok_or(TemplateError::MissingSeparator)?;
    if raw.len() - separator.end != request.body.len() {
        // A mixed LF/CRLF separator may look like an empty line here but
        // does not delimit a body under the shared HTTP parser.
        return Err(TemplateError::MissingSeparator);
    }
    let length = request.body.len().to_string();
    if lengths.is_empty() && !request.body.is_empty() {
        let mut header = format!("Content-Length: {length}").into_bytes();
        header.extend_from_slice(&raw[separator.clone()]);
        raw.splice(separator.start..separator.start, header);
    } else {
        for span in lengths.into_iter().rev() {
            raw.splice(span, length.bytes());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template(raw: impl AsRef<[u8]>) -> RequestTemplate {
        RequestTemplate {
            raw: raw.as_ref().to_vec(),
            target: Target {
                sni: Some("example.test".into()),
                ..Target::new("localhost", 443, true)
            },
        }
    }

    #[test]
    fn escaped_markers_and_editor_offsets_round_trip() {
        let t = template(r"é\§§a\§b§§§\\§c§");
        let p = t.positions().unwrap();
        assert_eq!(p.len(), 3);
        assert_eq!(&t.raw[p[0].range.clone()], r"a\§b".as_bytes());
        assert_eq!(p[0].default, "a§b".as_bytes());
        assert!(p[1].range.is_empty());
        assert_eq!(t.clear_markers().unwrap(), "é§a§b\\c".as_bytes());
        assert_eq!(
            t.render(Some((1, "§".as_bytes())), false).unwrap(),
            "é§a§b§\\c".as_bytes()
        );
        assert_eq!(
            serde_json::from_slice::<RequestTemplate>(&serde_json::to_vec(&t).unwrap()).unwrap(),
            t
        );
    }

    #[test]
    fn syntax_and_bounds_errors_include_offsets() {
        assert_eq!(
            template("xy§").positions(),
            Err(TemplateError::UnclosedMarker(2))
        );
        assert_eq!(
            template("§a§").render(Some((1, b"x")), false),
            Err(TemplateError::MissingPosition(1))
        );
    }

    #[test]
    fn length_edit_preserves_binary_body_and_duplicate_headers() {
        let t = template(
            "POST / HTTP/1.1\nX-a: a\nx-A:\tb\ncOnTent-Length:\t1  \nContent-length:1\n\n§a§",
        );
        let raw = t.render(Some((0, &[0xff; 10])), true).unwrap();
        assert_eq!(
            raw,
            [
                &b"POST / HTTP/1.1\nX-a: a\nx-A:\tb\ncOnTent-Length:\t10  \nContent-length:10\n\n"
                    [..],
                &[0xff; 10]
            ]
            .concat()
        );
        assert_eq!(
            t.render(Some((0, b"")), true).unwrap(),
            b"POST / HTTP/1.1\nX-a: a\nx-A:\tb\ncOnTent-Length:\t0  \nContent-length:0\n\n"
        );
    }

    #[test]
    fn inserts_length_only_when_appropriate() {
        let t = template("POST / HTTP/1.1\r\n\r\n§é§");
        assert_eq!(
            t.render(None, true).unwrap(),
            "POST / HTTP/1.1\r\nContent-Length: 2\r\n\r\né".as_bytes()
        );
        for raw in [
            "GET / HTTP/1.1\n\n",
            "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        ] {
            assert_eq!(template(raw).render(None, true).unwrap(), raw.as_bytes());
        }
    }

    #[test]
    fn rejects_ambiguous_length_edits() {
        assert_eq!(
            template("POST / HTTP/1.1\n\r\na: b").render(None, true),
            Err(TemplateError::MissingSeparator)
        );
        assert_eq!(
            template("GET / HTTP/1.1\r\n").render(None, true),
            Err(TemplateError::MissingSeparator)
        );
        assert_eq!(
            template("POST / HTTP/1.1\nContent-Length:\n 1\n\nx").render(None, true),
            Err(TemplateError::FoldedLength)
        );
    }
}
