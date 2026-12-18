//! Lightweight local source review for JavaScript and inline scripts.
//! Returns the first location and occurrence count for each construct.
//! No literals, destinations, operation names or source map URLs are retained.
//! This is a lexical approximation. Regular expression literals, nested
//! templates, generated code and malformed HTML may be misclassified.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Fetch,
    XmlHttpRequest,
    Axios,
    GraphqlQuery,
    GraphqlMutation,
    GraphqlSubscription,
    SourceMapDirective,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub kind: Kind,
    /// Zero-based UTF-8 byte offset into the entire document.
    pub offset: usize,
    /// One-based line and Unicode scalar column.
    pub line: usize,
    pub column: usize,
    pub occurrences: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    JavaScript,
    Html,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Analysis {
    pub observations: Vec<Observation>,
    pub truncated: bool,
}

/// Review up to [super::MAX_BODY] bytes of UTF-8 input. Inline locations
/// are relative to the document, including the opening script tag.
pub fn analyze(text: &str, source: Source) -> Analysis {
    static OPEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)<!--|<script(?:\s+(?:[^>"']|"[^"]*"|'[^']*')*)?>"#).unwrap()
    });
    static CLOSE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)</script\s*>").unwrap());
    static EXTERNAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\ssrc\s*=").unwrap());
    let truncated = text.len() > super::MAX_BODY;
    let text = &text[..text.floor_char_boundary(text.len().min(super::MAX_BODY))];
    let mut found = BTreeMap::<Kind, Observation>::new();
    let mut record = |kind, offset| {
        let item = found.entry(kind).or_insert_with(|| {
            let prefix = &text[..offset];
            let line = prefix.bytes().filter(|b| *b == b'\n').count() + 1;
            let column = prefix
                .rsplit_once('\n')
                .map_or(prefix, |(_, tail)| tail)
                .chars()
                .count()
                + 1;
            Observation {
                kind,
                offset,
                line,
                column,
                occurrences: 0,
            }
        });
        item.occurrences += 1;
    };
    match source {
        Source::JavaScript => inspect(text, 0, &mut record),
        Source::Html => {
            let mut cursor = 0;
            while let Some(open) = OPEN.find_at(text, cursor) {
                if open.as_str() == "<!--" {
                    let Some(end) = text[open.end()..].find("-->") else {
                        break;
                    };
                    cursor = open.end() + end + 3;
                    continue;
                }
                let Some(close) = CLOSE.find_at(text, open.end()) else {
                    break;
                };
                if !EXTERNAL.is_match(open.as_str()) {
                    inspect(&text[open.end()..close.start()], open.end(), &mut record);
                }
                cursor = close.end();
            }
        }
    }
    let mut observations: Vec<_> = found.into_values().collect();
    observations.sort_by_key(|o| o.offset);
    Analysis {
        observations,
        truncated,
    }
}

fn inspect(text: &str, base: usize, record: &mut impl FnMut(Kind, usize)) {
    static TOKENS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"//|/\*|["'`]|[a-zA-Z_$][a-zA-Z_0-9$]*"#).unwrap());
    static OPERATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(query|mutation|subscription)\s+(?:[a-zA-Z_][a-zA-Z0-9_]*\s*)?[({]").unwrap()
    });
    static AXIOS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:\.\s*(?:get|post|put|delete|patch|head|options|request)\s*)?\(").unwrap()
    });
    let mut cursor = 0;
    while let Some(token) = TOKENS.find_at(text, cursor) {
        cursor = token.end();
        let rest = &text[cursor..];
        let offset = base + token.start();
        match token.as_str() {
            "//" | "/*" => {
                let delimiter = if token.as_str() == "//" { "\n" } else { "*/" };
                let end = rest.find(delimiter).unwrap_or(rest.len());
                let content = rest[..end].trim_start();
                if let Some(value) = content
                    .strip_prefix(['#', '@'])
                    .and_then(|s| s.trim_start().strip_prefix("sourceMappingURL="))
                    && !value.trim().is_empty()
                {
                    record(Kind::SourceMapDirective, offset);
                }
                cursor += (end + delimiter.len()).min(rest.len());
            }
            "\"" | "'" | "`" => {
                let quote = token.as_str().as_bytes()[0];
                let mut escaped = false;
                let mut end = rest.len();
                for (i, b) in rest.bytes().enumerate() {
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == quote {
                        end = i;
                        break;
                    }
                }
                if quote == b'`' && text[..token.start()].trim_end().ends_with("gql") {
                    for captures in OPERATION.captures_iter(&rest[..end]) {
                        let kind = match &captures[1] {
                            "query" => Kind::GraphqlQuery,
                            "mutation" => Kind::GraphqlMutation,
                            _ => Kind::GraphqlSubscription,
                        };
                        record(kind, base + cursor + captures.get(1).unwrap().start());
                    }
                }
                cursor += (end + 1).min(rest.len());
            }
            "fetch" if rest.trim_start().starts_with('(') => record(Kind::Fetch, offset),
            "XMLHttpRequest" if rest.trim_start().starts_with('(') => {
                record(Kind::XmlHttpRequest, offset)
            }
            "axios" if AXIOS.is_match(rest.trim_start()) => record(Kind::Axios, offset),
            _ => (),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inline_locations_are_document_relative_and_deduplicated() {
        let html = "<!-- <script>axios()</script> -->\n<script>é fetch('/private');</script>\n<script>fetch(path); new XMLHttpRequest();</script><script src='x'>axios()</script>";
        let a = analyze(html, Source::Html);
        assert_eq!(a.observations.len(), 2);
        let first = &a.observations[0];
        assert_eq!(
            (first.kind, first.line, first.column, first.occurrences),
            (Kind::Fetch, 2, 11, 2)
        );
        assert_eq!(first.offset, html.find("fetch").unwrap());
        assert_eq!(a.observations[1].kind, Kind::XmlHttpRequest);
        assert!(!serde_json::to_string(&a).unwrap().contains("private"));
    }

    #[test]
    fn comments_strings_templates_and_map_directives() {
        let js = r#"// fetch('skip')
"axios(url)";
/* new XMLHttpRequest(); */
axios.post(path);
const doc=gql`query Q { x } mutation M { y } subscription S { z }`;
//# sourceMappingURL=app.js.map"#;
        let a = analyze(js, Source::JavaScript);
        assert_eq!(
            a.observations.iter().map(|o| o.kind).collect::<Vec<_>>(),
            [
                Kind::Axios,
                Kind::GraphqlQuery,
                Kind::GraphqlMutation,
                Kind::GraphqlSubscription,
                Kind::SourceMapDirective
            ]
        );
        assert!(!a.truncated);
    }

    #[test]
    fn utf8_limit_does_not_split_characters() {
        let text = "a".repeat(super::super::MAX_BODY - 1) + "é fetch()";
        let a = analyze(&text, Source::JavaScript);
        assert!(a.truncated && a.observations.is_empty());
    }
}
