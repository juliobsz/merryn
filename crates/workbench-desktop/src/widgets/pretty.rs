//! Content detection and lenient pretty-printing for the message editor.
//!
//! The formatters never reject input: malformed or truncated JSON, XML and
//! HTML are re-indented as far as their tokens allow and keep every
//! character, so a cut body still shows all of its bytes.

/// What a body looks like.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentKind {
    Json,
    Xml,
    Html,
    JavaScript,
    Css,
    Text,
    Binary,
    Empty,
}

impl ContentKind {
    /// Highlighter language of the code editor.
    pub fn language(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Xml | Self::Html => "html",
            Self::JavaScript => "javascript",
            Self::Css => "css",
            Self::Text | Self::Binary | Self::Empty => "text",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Json => "JSON",
            Self::Xml => "XML",
            Self::Html => "HTML",
            Self::JavaScript => "JavaScript",
            Self::Css => "CSS",
            Self::Text => "Text",
            Self::Binary => "Binary",
            Self::Empty => "Empty",
        }
    }
}

/// Classifies a body from its `Content-Type` and, failing that, its bytes.
pub fn detect(content_type: Option<&str>, body: &[u8]) -> ContentKind {
    if body.is_empty() {
        return ContentKind::Empty;
    }
    let ct = content_type.unwrap_or("").to_ascii_lowercase();
    if ct.contains("json") {
        return ContentKind::Json;
    }
    if ct.contains("html") {
        return ContentKind::Html;
    }
    if ct.contains("xml") || ct.contains("svg") {
        return ContentKind::Xml;
    }
    if ct.contains("javascript") || ct.contains("ecmascript") {
        return ContentKind::JavaScript;
    }
    if ct.contains("css") {
        return ContentKind::Css;
    }
    if looks_binary(body) {
        return ContentKind::Binary;
    }
    let text = String::from_utf8_lossy(&body[..body.len().min(512)]);
    let start = text.trim_start();
    if start.starts_with('{') || start.starts_with('[') {
        ContentKind::Json
    } else if start.len() >= 5 && start[..5].eq_ignore_ascii_case("<!doc")
        || start.to_ascii_lowercase().starts_with("<html")
    {
        ContentKind::Html
    } else if start.starts_with("<?xml") || start.starts_with('<') {
        ContentKind::Xml
    } else {
        ContentKind::Text
    }
}

/// Whether the bytes are unlikely to be text.
pub fn looks_binary(body: &[u8]) -> bool {
    let sample = &body[..body.len().min(1024)];
    if sample.contains(&0) {
        return true;
    }
    if std::str::from_utf8(sample).is_ok() {
        return false;
    }
    // A cut multi-byte sequence at the end is still text.
    let valid = match std::str::from_utf8(sample) {
        Ok(_) => sample.len(),
        Err(err) => err.valid_up_to(),
    };
    sample.len() - valid > 3
}

/// Pretty text of a body for its kind.
pub fn pretty(kind: ContentKind, text: &str) -> String {
    match kind {
        ContentKind::Json => pretty_json(text),
        ContentKind::Xml | ContentKind::Html => pretty_markup(text),
        _ => text.to_string(),
    }
}

/// Re-indents JSON by its tokens, two spaces per level.
pub fn pretty_json(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;
    let mut chars = text.chars().peekable();
    let newline = |out: &mut String, depth: usize| {
        out.push('\n');
        for _ in 0..depth {
            out.push_str("  ");
        }
    };
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '{' | '[' => {
                out.push(c);
                // Keep empty containers on one line.
                while chars.peek().is_some_and(|c| c.is_whitespace()) {
                    chars.next();
                }
                if matches!(chars.peek(), Some('}') | Some(']')) {
                    out.push(chars.next().unwrap_or(' '));
                } else {
                    depth += 1;
                    newline(&mut out, depth);
                }
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                newline(&mut out, depth);
                out.push(c);
            }
            ',' => {
                out.push(c);
                newline(&mut out, depth);
            }
            ':' => out.push_str(": "),
            c if c.is_whitespace() => {}
            c => out.push(c),
        }
    }
    out
}

/// Re-indents XML or HTML: one tag per line, text kept inline.
pub fn pretty_markup(text: &str) -> String {
    const VOID: &[&str] = &[
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
        "source", "track", "wbr", "!doctype",
    ];
    const RAW: &[&str] = &["script", "style", "pre", "textarea"];
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    let mut depth: usize = 0;
    let mut rest = text;
    let push_line = |out: &mut String, depth: usize, line: &str| {
        if !out.is_empty() {
            out.push('\n');
        }
        for _ in 0..depth {
            out.push_str("  ");
        }
        out.push_str(line);
    };
    while !rest.is_empty() {
        if let Some(start) = rest.find('<') {
            let before = rest[..start].trim();
            if !before.is_empty() {
                push_line(&mut out, depth, before);
            }
            rest = &rest[start..];
            let end = if rest.starts_with("<!--") {
                rest.find("-->").map(|e| e + 3)
            } else {
                rest.find('>').map(|e| e + 1)
            };
            let Some(end) = end else {
                push_line(&mut out, depth, rest.trim());
                break;
            };
            let tag = &rest[..end];
            rest = &rest[end..];
            let name: String = tag
                .trim_start_matches('<')
                .trim_start_matches('/')
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != '>' && *c != '/')
                .collect::<String>()
                .to_ascii_lowercase();
            if tag.starts_with("</") {
                depth = depth.saturating_sub(1);
                push_line(&mut out, depth, tag);
            } else if tag.starts_with("<!--")
                || tag.starts_with("<?")
                || tag.ends_with("/>")
                || VOID.contains(&name.as_str())
            {
                push_line(&mut out, depth, tag);
            } else if RAW.contains(&name.as_str()) {
                // Keep raw text elements verbatim up to their end tag.
                let close = format!("</{name}");
                let body_end = rest.to_ascii_lowercase().find(&close).unwrap_or(rest.len());
                let after = rest[body_end..]
                    .find('>')
                    .map_or(rest.len(), |e| body_end + e + 1);
                let mut line = tag.to_string();
                line.push_str(&rest[..after]);
                push_line(&mut out, depth, &line);
                rest = &rest[after..];
            } else {
                // Inline a short text child: <a>text</a>.
                let close = format!("</{name}>");
                if let Some(text_end) = rest.find('<')
                    && rest[text_end..].to_ascii_lowercase().starts_with(&close)
                    && !rest[..text_end].contains('\n')
                    && text_end < 120
                {
                    let mut line = tag.to_string();
                    line.push_str(rest[..text_end].trim());
                    line.push_str(&rest[text_end..text_end + close.len()]);
                    push_line(&mut out, depth, &line);
                    rest = &rest[text_end + close.len()..];
                } else {
                    push_line(&mut out, depth, tag);
                    depth += 1;
                }
            }
        } else {
            let tail = rest.trim();
            if !tail.is_empty() {
                push_line(&mut out, depth, tail);
            }
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_is_reindented_in_order_and_tolerates_truncation() {
        assert_eq!(
            pretty_json(r#"{"b":1,"a":[1,2],"e":{},"s":"x,{y}"}"#),
            "{\n  \"b\": 1,\n  \"a\": [\n    1,\n    2\n  ],\n  \"e\": {},\n  \"s\": \"x,{y}\"\n}"
        );
        assert_eq!(pretty_json(r#"{"a":[1,"#), "{\n  \"a\": [\n    1,\n    ");
    }

    #[test]
    fn markup_puts_one_tag_per_line_and_inlines_short_text() {
        assert_eq!(
            pretty_markup("<html><head><title>T</title></head><body><br><p>x</p></body></html>"),
            "<html>\n  <head>\n    <title>T</title>\n  </head>\n  <body>\n    <br>\n    <p>x</p>\n  </body>\n</html>"
        );
        assert_eq!(
            pretty_markup("<div><script>if (a<b) {}</script></div>"),
            "<div>\n  <script>if (a<b) {}</script>\n</div>"
        );
    }

    #[test]
    fn detection_prefers_content_type_then_sniffs() {
        assert_eq!(
            detect(Some("application/json; charset=utf-8"), b"x"),
            ContentKind::Json
        );
        assert_eq!(detect(None, b"  [1]"), ContentKind::Json);
        assert_eq!(detect(None, b"<!DOCTYPE html><html>"), ContentKind::Html);
        assert_eq!(detect(None, b"<?xml version='1.0'?><a/>"), ContentKind::Xml);
        assert_eq!(detect(None, &[0, 1, 2, 3]), ContentKind::Binary);
        assert_eq!(detect(None, b""), ContentKind::Empty);
        assert_eq!(detect(None, b"hello"), ContentKind::Text);
    }
}
