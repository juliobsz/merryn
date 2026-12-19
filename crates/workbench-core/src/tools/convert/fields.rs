use super::{Error, Format, MAX_BYTES, MAX_DEPTH, Value};
use crate::tools::codec::{Format as Codec, Operation, UrlMode};
use serde_json::Map;
use url::form_urlencoded::Serializer;

const MAX_FIELDS: usize = 16384;

fn component(s: &str) -> Result<String, Error> {
    let bytes = Operation::Decode(Codec::Url(UrlMode::Component))
        .apply(s.replace('+', " ").as_bytes(), None)
        .map_err(|e| Error::Field(e.to_string()))?;
    String::from_utf8(bytes).map_err(|e| Error::Utf8(e.utf8_error().valid_up_to()))
}

pub(super) fn parse_form(s: &str) -> Result<Value, Error> {
    let mut root = Value::Null;
    for (n, pair) in s.split('&').filter(|p| !p.is_empty()).enumerate() {
        if n >= MAX_FIELDS {
            return Err(Error::Limit);
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        insert(&mut root, &component(k)?, component(v)?)?;
    }
    Ok(finish(root))
}

fn finish(value: Value) -> Value {
    if value.is_null() {
        Value::Object(Map::new())
    } else {
        value
    }
}

fn insert(root: &mut Value, key: &str, value: String) -> Result<(), Error> {
    let bad = || Error::Field(key.into());
    let (name, mut suffix) = key.split_at(key.find('[').unwrap_or(key.len()));
    if key.is_empty() || name.contains(']') {
        return Err(bad());
    }
    let mut node = root;
    if !name.is_empty() {
        if node.is_null() {
            *node = Value::Object(Map::new())
        }
        node = node
            .as_object_mut()
            .ok_or_else(bad)?
            .entry(name)
            .or_insert(Value::Null);
    }
    let mut depth = 1;
    while !suffix.is_empty() {
        depth += 1;
        if depth > MAX_DEPTH {
            return Err(Error::Limit);
        }
        let (part, rest) = suffix
            .strip_prefix('[')
            .and_then(|s| s.split_once(']'))
            .ok_or_else(bad)?;
        if part.contains('[') {
            return Err(bad());
        }
        suffix = rest;
        if part.bytes().all(|b| b.is_ascii_digit()) {
            if node.is_null() {
                *node = Value::Array(Vec::new())
            }
            let array = node.as_array_mut().ok_or_else(bad)?;
            let index = if part.is_empty() {
                array.len()
            } else {
                part.parse().map_err(|_| bad())?
            };
            // Never allocate holes based on an untrusted index.
            if index == array.len() {
                array.push(Value::Null)
            }
            node = array.get_mut(index).ok_or_else(bad)?;
        } else {
            if node.is_null() {
                *node = Value::Object(Map::new())
            }
            node = node
                .as_object_mut()
                .ok_or_else(bad)?
                .entry(part)
                .or_insert(Value::Null);
        }
    }
    let next = Value::String(value);
    match node {
        Value::Null => *node = next,
        Value::String(_) => *node = Value::Array(vec![node.take(), next]),
        Value::Array(a) if a.first().is_none_or(Value::is_string) => a.push(next),
        _ => return Err(bad()),
    }
    Ok(())
}

pub(super) fn parse_multipart(s: &str, boundary: &str) -> Result<Value, Error> {
    if boundary.is_empty()
        || boundary.len() > 70
        || !boundary.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
    {
        return Err(Error::Multipart);
    }
    let marker = format!("--{boundary}");
    let delimiter = format!("\r\n{marker}");
    let mut rest = s.strip_prefix(&marker).ok_or(Error::Multipart)?;
    let mut root = Value::Null;
    for _ in 0..=MAX_FIELDS {
        if rest == "--" || rest.starts_with("--\r\n") {
            return Ok(finish(root));
        }
        let (headers, data) = rest
            .strip_prefix("\r\n")
            .and_then(|v| v.split_once("\r\n\r\n"))
            .ok_or(Error::Multipart)?;
        let mut name = None;
        for line in headers.split("\r\n") {
            let (k, v) = line.split_once(':').ok_or(Error::Multipart)?;
            if k.eq_ignore_ascii_case("content-disposition") {
                if name.is_some() {
                    return Err(Error::Multipart);
                }
                let disposition = format!("application/{}", v.trim())
                    .parse::<mime::Mime>()
                    .map_err(|_| Error::Multipart)?;
                if disposition.subtype() != "form-data"
                    || disposition
                        .params()
                        .any(|(n, _)| n.as_str().starts_with("filename"))
                {
                    return Err(Error::Multipart);
                }
                name = Some(
                    disposition
                        .get_param("name")
                        .ok_or(Error::Multipart)?
                        .as_str()
                        .to_owned(),
                );
            } else if k.eq_ignore_ascii_case("content-transfer-encoding") {
                return Err(Error::Multipart);
            }
        }
        let end = data
            .match_indices(&delimiter)
            .find_map(|(i, _)| {
                let after = &data[i + delimiter.len()..];
                (after.starts_with("\r\n") || after == "--" || after.starts_with("--\r\n"))
                    .then_some(i)
            })
            .ok_or(Error::Multipart)?;
        insert(
            &mut root,
            &name.ok_or(Error::Multipart)?,
            data[..end].into(),
        )?;
        rest = &data[end + delimiter.len()..];
    }
    Err(Error::Limit)
}

fn flatten(
    v: &Value,
    key: &str,
    depth: usize,
    emit: &mut impl FnMut(&str, &str) -> Result<(), Error>,
) -> Result<(), Error> {
    if depth > MAX_DEPTH || key.len() > MAX_BYTES {
        return Err(Error::Limit);
    }
    match v {
        Value::Object(map) => {
            if depth > 0 && map.is_empty() {
                return Err(Error::Field(key.into()));
            }
            for (name, value) in map {
                if name.is_empty()
                    || name.contains(['[', ']'])
                    || (depth > 0 && name.bytes().all(|b| b.is_ascii_digit()))
                {
                    return Err(Error::Field(name.clone()));
                }
                let path = if depth == 0 {
                    name.clone()
                } else {
                    format!("{key}[{name}]")
                };
                flatten(value, &path, depth + 1, emit)?;
            }
        }
        Value::Array(items) => {
            if items.is_empty() {
                return Err(Error::Field(key.into()));
            }
            for (i, item) in items.iter().enumerate() {
                flatten(item, &format!("{key}[{i}]"), depth + 1, emit)?
            }
        }
        _ if key.is_empty() => return Err(Error::Field("expected an object or array".into())),
        Value::String(s) => emit(key, s)?,
        _ => emit(key, &v.to_string())?,
    }
    Ok(())
}

pub(super) fn encode(value: &Value, to: Format) -> Result<(String, String), Error> {
    use rand::{TryRng, rngs::SysRng};
    use std::fmt::Write;
    let mut out = String::new();
    let mut count = 0;
    let mut random = [0; 18];
    if to == Format::Multipart {
        SysRng
            .try_fill_bytes(&mut random)
            .map_err(|_| Error::Multipart)?
    }
    let boundary = data_encoding::HEXLOWER.encode(&random);
    flatten(value, "", 0, &mut |key, v| {
        count += 1;
        if count > MAX_FIELDS {
            return Err(Error::Limit);
        }
        if to == Format::Form {
            Serializer::new(&mut out).append_pair(key, v).finish();
        } else {
            if key.contains(['"', '\\'])
                || key.chars().any(char::is_control)
                || v.contains(&boundary)
            {
                return Err(Error::Multipart);
            }
            write!(
                out,
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{key}\"\r\n\r\n{v}\r\n"
            )
            .map_err(|_| Error::Limit)?;
        }
        if out.len() > MAX_BYTES {
            return Err(Error::Limit);
        }
        Ok(())
    })?;
    if to == Format::Form {
        Ok(("application/x-www-form-urlencoded".into(), out))
    } else {
        write!(out, "--{boundary}--\r\n").map_err(|_| Error::Limit)?;
        Ok((format!("multipart/form-data; boundary={boundary}"), out))
    }
}
