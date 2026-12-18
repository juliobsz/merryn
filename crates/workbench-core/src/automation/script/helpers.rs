use base64::{Engine as _, engine::general_purpose::STANDARD};
use md5::Md5;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, percent_encode};
use regex::{Regex, RegexBuilder};
use rhai::{Array, Blob, Dynamic, Engine};
use sha2::{Digest, Sha256};

use super::Native;

const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

pub(crate) fn encode_url(value: &[u8]) -> String {
    percent_encode(value, COMPONENT).to_string()
}

pub(crate) fn decode_url(value: &str) -> Result<Vec<u8>, String> {
    for (i, b) in value.bytes().enumerate() {
        if b == b'%'
            && !value
                .as_bytes()
                .get(i + 1..i + 3)
                .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit))
        {
            return Err("invalid percent escape".into());
        }
    }
    Ok(percent_decode_str(value).collect())
}

pub(crate) fn regex(pattern: &str) -> Result<Regex, String> {
    if pattern.len() > 4096 {
        return Err("regex too long".into());
    }
    RegexBuilder::new(pattern)
        .size_limit(512 * 1024)
        .dfa_size_limit(512 * 1024)
        .build()
        .map_err(|e| e.to_string())
}

fn utf8(data: Blob) -> Native<String> {
    String::from_utf8(data).map_err(|e| e.to_string().into())
}

pub(super) fn register(engine: &mut Engine, max: usize, timeout: std::time::Duration) {
    engine
        .register_fn("contains", |s: &str, t: &str| s.contains(t))
        .register_fn("starts_with", |s: &str, t: &str| s.starts_with(t))
        .register_fn("ends_with", |s: &str, t: &str| s.ends_with(t))
        .register_fn("len", |s: &str| s.chars().count() as i64)
        .register_fn("len", |s: &mut Array| s.len() as i64)
        .register_fn("len", |s: &mut Blob| s.len() as i64)
        .register_fn("push", |a: &mut Array, item: Dynamic| a.push(item))
        .register_fn("utf8", utf8)
        .register_fn("base64_encode", |s: &str| STANDARD.encode(s))
        .register_fn("base64_encode", |b: Blob| STANDARD.encode(b))
        .register_fn("base64_decode", |s: &str| -> Native<Blob> {
            STANDARD.decode(s).map_err(|e| e.to_string().into())
        })
        .register_fn("hex_encode", |s: &str| hex::encode(s))
        .register_fn("hex_encode", |b: Blob| hex::encode(b))
        .register_fn("hex_decode", |s: &str| -> Native<Blob> {
            hex::decode(s).map_err(|e| e.to_string().into())
        })
        .register_fn("url_encode", |s: &str| encode_url(s.as_bytes()))
        .register_fn("url_decode", |s: &str| utf8(decode_url(s)?))
        .register_fn("sha256", |s: &str| hex::encode(Sha256::digest(s)))
        .register_fn("sha256", |b: Blob| hex::encode(Sha256::digest(b)))
        .register_fn("md5", |s: &str| hex::encode(Md5::digest(s)))
        .register_fn("md5", |b: Blob| hex::encode(Md5::digest(b)))
        .register_fn("json_parse", |s: &str| -> Native<Dynamic> {
            let value: serde_json::Value = serde_json::from_str(s).map_err(|e| e.to_string())?;
            rhai::serde::to_dynamic(value)
        })
        .register_fn("json_stringify", move |value: Dynamic| -> Native<String> {
            // Fixed writer also bounds expansion from escaping and map keys.
            let mut out = vec![0; max];
            let mut cursor = std::io::Cursor::new(out.as_mut_slice());
            serde_json::to_writer(&mut cursor, &value).map_err(|e| e.to_string())?;
            let len = cursor.position() as usize;
            out.truncate(len);
            utf8(out)
        })
        .register_fn("regex_match", |s: &str, p: &str| -> Native<bool> {
            Ok(regex(p)?.is_match(s))
        })
        .register_fn(
            "regex_replace",
            move |s: &str, p: &str, replacement: &str| -> Native<String> {
                // Literal replacement. Check growth before appending each match.
                let start = std::time::Instant::now();
                let mut out = String::new();
                let mut end = 0;
                for (i, m) in regex(p)?.find_iter(s).enumerate() {
                    if start.elapsed() >= timeout
                        || i >= 4096
                        || out.len() + m.start() - end + replacement.len() > max
                    {
                        return Err("replacement limit exceeded".into());
                    }
                    out.push_str(&s[end..m.start()]);
                    out.push_str(replacement);
                    end = m.end();
                }
                out.push_str(&s[end..]);
                Ok(out)
            },
        );
}
