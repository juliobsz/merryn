use super::{EditError, FieldKind};
use crate::net::message::percent_decode;
use base64::{
    Engine,
    engine::general_purpose::{self, GeneralPurpose},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Outermost layer first. A JWT exposes its payload. The signature is
/// preserved verbatim and is no longer valid after changing the payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Encoding {
    Url { plus: bool },
    Base64 { url_safe: bool, padded: bool },
    Jwt { prefix: String, signature: String },
    Html,
    JsonString,
    JsonScalar,
}

fn codec(url_safe: bool, padded: bool) -> &'static GeneralPurpose {
    match (url_safe, padded) {
        (false, true) => &general_purpose::STANDARD,
        (false, false) => &general_purpose::STANDARD_NO_PAD,
        (true, true) => &general_purpose::URL_SAFE,
        (true, false) => &general_purpose::URL_SAFE_NO_PAD,
    }
}

fn base64(s: &str) -> Option<(String, Encoding)> {
    if s.len() < 4 {
        return None;
    }
    let url_safe = s.contains(['-', '_']);
    let padded = s.ends_with('=');
    let bytes = codec(url_safe, padded).decode(s).ok()?;
    let value = String::from_utf8(bytes).ok()?;
    if value.chars().any(|c| c.is_control() && !c.is_whitespace()) {
        return None;
    }
    Some((value, Encoding::Base64 { url_safe, padded }))
}

fn jwt(s: &str) -> Option<(String, Encoding)> {
    let token = s.strip_prefix("Bearer ").unwrap_or(s);
    let mut parts = token.split('.');
    let header = parts.next()?;
    let payload = parts.next()?;
    let signature = parts.next()?;
    if parts.next().is_some()
        || !signature
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return None;
    }
    let decoder = codec(true, false);
    let header_json: Value = serde_json::from_slice(&decoder.decode(header).ok()?).ok()?;
    header_json.get("alg")?.as_str()?;
    let value = String::from_utf8(decoder.decode(payload).ok()?).ok()?;
    if !serde_json::from_str::<Value>(&value).ok()?.is_object() {
        return None;
    }
    Some((
        value,
        Encoding::Jwt {
            prefix: s[..s.len() - payload.len() - signature.len() - 1].into(),
            signature: signature.into(),
        },
    ))
}

fn entity(s: &str) -> Option<char> {
    Some(match s {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        _ => {
            let n = s.strip_prefix('#')?;
            let n = if let Some(hex) = n.strip_prefix(['x', 'X']) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                n.parse().ok()?
            };
            char::from_u32(n)?
        }
    })
}

fn html(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some((before, after)) = rest.split_once('&') {
        out.push_str(before);
        if let Some(i) = after.bytes().take(12).position(|c| c == b';')
            && let Some(ch) = entity(&after[..i])
        {
            out.push(ch);
            rest = &after[i + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

pub(super) fn decode(kind: FieldKind, mut value: String) -> (String, Vec<Encoding>) {
    let mut chain = Vec::new();
    if kind == FieldKind::Json {
        if let Ok(s) = serde_json::from_str::<String>(&value) {
            value = s;
            chain.push(Encoding::JsonString);
        } else {
            return (value, vec![Encoding::JsonScalar]);
        }
    }
    let param = matches!(kind, FieldKind::Query | FieldKind::Form);
    if param || kind == FieldKind::Path {
        let plus =
            param && (value.contains('+') || kind == FieldKind::Form && !value.contains("%20"));
        value = percent_decode(&value, param);
        chain.push(Encoding::Url { plus });
    }
    for _ in 0..6 {
        if let Some((next, layer)) = jwt(&value) {
            value = next;
            chain.push(layer);
            break;
        }
        if value.contains('%') {
            let next = percent_decode(&value, false);
            if next != value && !next.contains('\u{fffd}') {
                chain.push(Encoding::Url { plus: false });
                value = next;
                continue;
            }
        }
        if value.contains('&') {
            let next = html(&value);
            if next != value {
                chain.push(Encoding::Html);
                value = next;
                continue;
            }
        }
        if let Some((next, layer)) = base64(&value) {
            chain.push(layer);
            value = next;
            continue;
        }
        break;
    }
    (value, chain)
}

fn url_encode(s: &str, plus: bool) -> String {
    let mut result = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            result.push(b as char);
        } else if b == b' ' && plus {
            result.push('+');
        } else {
            result.push_str(&format!("%{b:02X}"));
        }
    }
    result
}

pub(super) fn encode(chain: &[Encoding], s: &str) -> Result<String, EditError> {
    let mut value = s.to_owned();
    for layer in chain.iter().rev() {
        value = match layer {
            Encoding::Url { plus } => url_encode(&value, *plus),
            Encoding::Html => value
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('"', "&quot;")
                .replace('\'', "&#39;"),
            Encoding::Base64 { url_safe, padded } => codec(*url_safe, *padded).encode(value),
            Encoding::Jwt { prefix, signature } => {
                if !serde_json::from_str::<Value>(&value).is_ok_and(|v| v.is_object()) {
                    return Err(EditError::InvalidValue);
                }
                format!("{prefix}{}.{signature}", codec(true, false).encode(value))
            }
            Encoding::JsonString => {
                serde_json::to_string(&value).map_err(|_| EditError::InvalidValue)?
            }
            Encoding::JsonScalar => {
                if !matches!(
                    serde_json::from_str::<Value>(&value),
                    Ok(Value::Null | Value::Bool(_) | Value::Number(_))
                ) {
                    return Err(EditError::InvalidValue);
                }
                value
            }
        };
    }
    Ok(value)
}
