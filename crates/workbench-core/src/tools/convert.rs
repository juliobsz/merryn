//! Text body conversion and display-only pretty printing. JSON is the intermediate
//! model. Form and multipart values are strings, with bracket paths for nested
//! objects and zero-based arrays. XML uses the document element as an envelope,
//! repeated siblings as arrays and attributes as @name. Generated XML carries
//! type annotations for lossless JSON round trips. No DTDs or file uploads.

use crate::net::ParsedRequest;
use mime::Mime;
use serde::{Deserialize, Serialize};
use serde_json::Value;
mod fields;
mod markup;
#[cfg(test)]
mod tests;

pub const MAX_BYTES: usize = 1024 * 1024;

const MAX_DEPTH: usize = 48;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Format {
    Json,
    Xml,
    Form,
    Multipart,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pretty {
    Json,
    Xml,
    Html,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Body {
    pub content_type: String,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum Error {
    #[error("body exceeds size, depth or field limit")]
    Limit,
    #[error("unsupported or missing content type")]
    ContentType,
    #[error("decode transfer and content encodings first")]
    Encoded,
    #[error("invalid UTF-8 at byte {0}")]
    Utf8(usize),
    #[error("invalid JSON: {0}")]
    Json(String),
    #[error("invalid XML or HTML: {0}")]
    Markup(String),
    #[error("ambiguous or invalid form path or value: {0}")]
    Field(String),
    #[error("invalid or unsupported multipart field")]
    Multipart,
}

fn json(e: serde_json::Error) -> Error {
    Error::Json(e.to_string())
}

fn text(bytes: &[u8]) -> Result<&str, Error> {
    if bytes.len() > MAX_BYTES {
        return Err(Error::Limit);
    }
    std::str::from_utf8(bytes).map_err(|e| Error::Utf8(e.valid_up_to()))
}

fn bounded(value: String) -> Result<String, Error> {
    if value.len() > MAX_BYTES {
        Err(Error::Limit)
    } else {
        Ok(value)
    }
}

fn parse_json(input: &str) -> Result<Value, Error> {
    serde_json::from_str(input).map_err(json)
}

fn media(input: &str) -> Result<Mime, Error> {
    let m = input.parse::<Mime>().map_err(|_| Error::ContentType)?;
    if m.get_param("charset").is_some_and(|s| s != "utf-8") {
        return Err(Error::ContentType);
    }
    Ok(m)
}

fn format(m: &Mime) -> Result<Format, Error> {
    match m.essence_str() {
        "application/json" => Ok(Format::Json),
        "text/xml" | "application/xml" => Ok(Format::Xml),
        "application/x-www-form-urlencoded" => Ok(Format::Form),
        "multipart/form-data" => Ok(Format::Multipart),
        _ if m.suffix() == Some(mime::JSON) => Ok(Format::Json),
        _ if m.suffix() == Some(mime::XML) => Ok(Format::Xml),
        _ => Err(Error::ContentType),
    }
}

/// Read the source media type (including a multipart boundary) and produce
/// a replacement body with its complete Content-Type value.
pub fn convert(body: &[u8], content_type: &str, to: Format) -> Result<Body, Error> {
    let s = text(body)?;
    let m = media(content_type)?;
    let value = match format(&m)? {
        Format::Json => parse_json(s)?,
        Format::Xml => markup::parse(s)?,
        Format::Form => fields::parse_form(s)?,
        Format::Multipart => {
            fields::parse_multipart(s, m.get_param("boundary").ok_or(Error::Multipart)?.as_str())?
        }
    };
    let (content_type, s) = match to {
        Format::Json => (
            "application/json".into(),
            serde_json::to_string(&value).map_err(json)?,
        ),
        Format::Xml => ("application/xml".into(), markup::xml(&value)?),
        Format::Form | Format::Multipart => fields::encode(&value, to)?,
    };
    Ok(Body {
        content_type,
        bytes: bounded(s)?.into_bytes(),
    })
}

/// Atomic on failure. Refuses encoded bodies instead of rewriting their framing.
pub fn rewrite(request: &mut ParsedRequest, to: Format) -> Result<(), Error> {
    for name in ["transfer-encoding", "content-encoding"] {
        if request
            .headers
            .get_all(name)
            .any(|s| !s.eq_ignore_ascii_case("identity"))
        {
            return Err(Error::Encoded);
        }
    }
    let body = convert(
        &request.body,
        request
            .headers
            .get("content-type")
            .ok_or(Error::ContentType)?,
        to,
    )?;
    request.headers.remove("transfer-encoding");
    request.headers.set("Content-Type", body.content_type);
    request
        .headers
        .set("Content-Length", body.bytes.len().to_string());
    request.body = body.bytes;
    Ok(())
}

// Keep allocation proportional to actual output even for small editor selections.
// Checking the write budget here also limits indentation amplification.
pub(super) fn pretty_json(value: &Value) -> Result<String, Error> {
    struct Bounded(Vec<u8>);
    impl std::io::Write for Bounded {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if data.len() > MAX_BYTES - self.0.len() {
                return Err(std::io::ErrorKind::FileTooLarge.into());
            }
            self.0.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut out = Bounded(Vec::new());
    serde_json::to_writer_pretty(&mut out, value).map_err(|_| Error::Limit)?;
    String::from_utf8(out.0).map_err(|e| Error::Utf8(e.utf8_error().valid_up_to()))
}

/// Format a UTF-8 editor view with a one MiB cap on both input and output.
pub fn pretty(body: &[u8], kind: Pretty) -> Result<String, Error> {
    let s = text(body)?;
    match kind {
        Pretty::Json => pretty_json(&parse_json(s)?),
        Pretty::Xml => markup::pretty_xml(s),
        Pretty::Html => markup::pretty_html(s),
    }
}
