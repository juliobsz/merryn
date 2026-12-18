use super::{Error, MAX_BYTES, MAX_DEPTH, Value, bounded};
use roxmltree::{Document, Node, ParsingOptions};
use serde_json::Map;
use std::fmt::Write;

fn bad() -> Error {
    Error::Markup("unsupported or malformed markup".into())
}

fn document(s: &str) -> Result<Document<'_>, Error> {
    Document::parse_with_options(
        s,
        ParsingOptions {
            nodes_limit: 65536,
            ..Default::default()
        },
    )
    .map_err(|e| Error::Markup(e.to_string()))
}

fn escape(s: &str, out: &mut String) -> Result<(), Error> {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#13;"),
            '\n' => out.push_str("&#10;"),
            '\t' => out.push_str("&#9;"),
            '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => return Err(bad()),
            _ => out.push(c),
        }
        if out.len() > MAX_BYTES {
            return Err(Error::Limit);
        }
    }
    Ok(())
}

pub(super) fn xml(value: &Value) -> Result<String, Error> {
    let mut out = String::new();
    element("root", value, 0, &mut out)?;
    bounded(out)
}

fn element(key: &str, value: &Value, depth: usize, out: &mut String) -> Result<(), Error> {
    if depth > MAX_DEPTH || out.len() > MAX_BYTES {
        return Err(Error::Limit);
    }
    let normal = key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b));
    let name = if normal { key } else { "field" };
    out.push('<');
    out.push_str(name);
    if !normal {
        out.push_str(" json-key=\"");
        escape(key, out)?;
        out.push('"');
    }
    match value {
        Value::Array(items) => {
            out.push_str(" json-type=\"array\">");
            for item in items {
                element("item", item, depth + 1, out)?
            }
        }
        Value::Object(map) => {
            out.push_str(" json-type=\"object\">");
            for (k, v) in map {
                element(k, v, depth + 1, out)?
            }
        }
        Value::String(s) => {
            out.push_str(" json-type=\"string\">");
            escape(s, out)?
        }
        _ => write!(out, " json-type=\"scalar\">{value}").map_err(|_| Error::Limit)?,
    }
    write!(out, "</{name}>").map_err(|_| Error::Limit)
}

pub(super) fn parse(s: &str) -> Result<Value, Error> {
    let doc = document(s)?;
    let root = doc.root_element();
    value(
        root,
        root.has_tag_name("root") && root.has_attribute("json-type"),
        0,
    )
}

fn value(node: Node<'_, '_>, typed: bool, depth: usize) -> Result<Value, Error> {
    if depth > MAX_DEPTH {
        return Err(Error::Limit);
    }
    if node.tag_name().namespace().is_some() {
        return Err(bad());
    }
    let mut map = Map::new();
    let mut text = String::new();
    for child in node.children().filter(Node::is_text) {
        text.push_str(child.text().unwrap_or_default())
    }
    let elements = node.children().filter(Node::is_element);
    let children = node.children().any(|c| c.is_element());
    if typed {
        match node.attribute("json-type") {
            Some("array") if text.trim().is_empty() => {
                return elements
                    .map(|c| value(c, true, depth + 1))
                    .collect::<Result<Vec<_>, _>>()
                    .map(Value::Array);
            }
            Some("object") if text.trim().is_empty() => {}
            Some("string") if !children => return Ok(Value::String(text)),
            Some("scalar") if !children => {
                let scalar: Value = serde_json::from_str(&text).map_err(super::json)?;
                if scalar.is_number() || scalar.is_boolean() || scalar.is_null() {
                    return Ok(scalar);
                }
                return Err(bad());
            }
            _ => return Err(bad()),
        }
    } else {
        for attr in node.attributes() {
            if attr.namespace().is_some() {
                return Err(bad());
            }
            map.insert(format!("@{}", attr.name()), attr.value().into());
        }
        if !children && map.is_empty() {
            return Ok(Value::String(text));
        }
        if !text.trim().is_empty() {
            map.insert("#text".into(), text.into());
        }
    }
    for child in elements {
        let mut key = child.tag_name().name();
        if typed {
            key = child.attribute("json-key").unwrap_or(key)
        }
        let item = value(child, typed, depth + 1)?;
        match map.get_mut(key) {
            None => {
                map.insert(key.into(), item);
            }
            Some(_) if typed => return Err(bad()),
            Some(Value::Array(a)) => a.push(item),
            Some(old) => *old = Value::Array(vec![old.take(), item]),
        }
    }
    Ok(Value::Object(map))
}

fn line(out: &mut String, depth: usize, s: &str) -> Result<(), Error> {
    if depth > MAX_DEPTH || out.len() + depth * 2 + s.len() + 1 > MAX_BYTES {
        return Err(Error::Limit);
    }
    if !out.is_empty() {
        out.push('\n')
    }
    out.push_str(&"  ".repeat(depth));
    out.push_str(s);
    Ok(())
}

fn render(s: &str, n: Node<'_, '_>, depth: usize, out: &mut String) -> Result<(), Error> {
    let r = n.range();
    let raw = &s[r.clone()];
    if !n.is_element()
        || !n
            .children()
            .any(|c| c.is_element() || c.is_comment() || c.is_pi())
        || n.attribute(("http://www.w3.org/XML/1998/namespace", "space")) == Some("preserve")
        || n.children()
            .any(|c| c.is_text() && !c.text().unwrap_or_default().trim().is_empty())
    {
        return line(out, depth, raw);
    }
    let first = n.first_child().ok_or_else(bad)?.range().start;
    let last = n.last_child().ok_or_else(bad)?.range().end;
    line(out, depth, s.get(r.start..first).ok_or_else(bad)?)?;
    for child in n.children().filter(|c| !c.is_text()) {
        render(s, child, depth + 1, out)?
    }
    line(out, depth, s.get(last..r.end).ok_or_else(bad)?)
}

pub(super) fn pretty_xml(s: &str) -> Result<String, Error> {
    let doc = document(s)?;
    let mut out = String::new();
    let root = doc.root_element();
    let r = root.range();
    out.push_str(s[..r.start].trim());
    render(s, root, 0, &mut out)?;
    let tail = s[r.end..].trim();
    if !tail.is_empty() {
        line(&mut out, 0, tail)?
    }
    bounded(out)
}

// Preserve source spelling and raw-text blocks. This is a display formatter,
// not a sanitizer or a browser DOM repair pass.
fn tag_end(s: &str) -> Result<usize, Error> {
    if s.starts_with("<!--") {
        return s.find("-->").map(|i| i + 3).ok_or_else(bad);
    }
    let mut quote = None;
    for (i, c) in s.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c == '>' => return Ok(i + 1),
            _ => (),
        }
    }
    Err(bad())
}

pub(super) fn pretty_html(s: &str) -> Result<String, Error> {
    let lower = s.to_ascii_lowercase();
    let mut out = String::new();
    let mut i = 0;
    let mut depth: usize = 0;
    while i < s.len() {
        let rest = &s[i..];
        if !rest.starts_with('<') {
            let end = rest.find('<').unwrap_or(rest.len());
            let text = rest[..end].trim();
            if !text.is_empty() {
                line(&mut out, depth, text)?
            }
            i += end;
            continue;
        }
        let end = i + tag_end(rest)?;
        let tag = &s[i..end];
        let closing = tag.starts_with("</");
        let name = lower[i + 1..end]
            .trim_start_matches('/')
            .split([' ', '\n', '\r', '\t', '/', '>'])
            .next()
            .unwrap_or("");
        if closing {
            depth = depth.saturating_sub(1)
        }
        if !closing && matches!(name, "pre" | "script" | "style" | "textarea" | "title") {
            let close = format!("</{name}");
            let stop = lower[end..]
                .match_indices(&close)
                .find_map(|(pos, _)| {
                    let at = end + pos + close.len();
                    lower[at..]
                        .starts_with(|c: char| c == '>' || c.is_ascii_whitespace())
                        .then_some(at)
                })
                .ok_or_else(bad)?;
            let finish = stop + tag_end(&s[stop..])?;
            line(&mut out, depth, &s[i..finish])?;
            i = finish;
            continue;
        }
        line(&mut out, depth, tag)?;
        if !closing
            && !tag.ends_with("/>")
            && !name.starts_with(['!', '?'])
            && !matches!(
                name,
                "area"
                    | "base"
                    | "br"
                    | "col"
                    | "embed"
                    | "hr"
                    | "img"
                    | "input"
                    | "link"
                    | "meta"
                    | "param"
                    | "source"
                    | "track"
                    | "wbr"
            )
        {
            depth += 1
        }
        i = end;
    }
    bounded(out)
}
