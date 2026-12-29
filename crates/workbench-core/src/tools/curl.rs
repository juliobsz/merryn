//! cURL import and copy-as-cURL.
//!
//! Parsing is deliberately data-only. A command is shell-tokenized and turned
//! into an HTTP request without spawning a process.

use crate::net::{ParsedRequest, Target};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::fmt;
use url::{Position, Url};
mod shell;
use shell::quote;

#[derive(Serialize, Deserialize)]
#[serde(remote = "Target")]
struct TargetDef {
    host: String,
    port: u16,
    tls: bool,
    sni: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CurlRequest {
    #[serde(with = "TargetDef")]
    pub target: Target,
    pub raw: Vec<u8>,
    pub method: String,
    pub follow_redirects: bool,
    pub ignore_tls_errors: bool,
    pub http_version: String,
}

impl CurlRequest {
    pub fn parsed(&self) -> Result<ParsedRequest, crate::net::ParseError> {
        ParsedRequest::parse(&self.raw)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsupportedOption {
    pub option: String,
    pub position: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CurlError {
    Empty,
    Tokenize { position: usize, message: String },
    MissingValue { option: String, position: usize },
    Unsupported(UnsupportedOption),
    InvalidUrl(String),
    InvalidHeader(String),
    InvalidData(String),
}

impl fmt::Display for CurlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "empty cURL command"),
            Self::Tokenize { position, message } => {
                write!(f, "tokenization error at {position}: {message}")
            }
            Self::MissingValue { option, position } => {
                write!(f, "missing value for {option} at token {position}")
            }
            Self::Unsupported(o) => {
                write!(f, "unsupported option {} at token {}", o.option, o.position)
            }
            Self::InvalidUrl(e) => write!(f, "invalid URL: {e}"),
            Self::InvalidHeader(e) => write!(f, "invalid header: {e}"),
            Self::InvalidData(e) => write!(f, "invalid data: {e}"),
        }
    }
}
impl std::error::Error for CurlError {}

/// Split into unexpanded shell words. Offsets in tokenizer errors are bytes.
/// Option positions are zero-based word indices, including the executable.
pub fn shell_tokenize(input: &str) -> Result<Vec<Vec<u8>>, CurlError> {
    shell::tokenize(input)
}

fn text(bytes: &[u8]) -> Result<&str, CurlError> {
    std::str::from_utf8(bytes)
        .map_err(|_| CurlError::InvalidData("expected UTF-8 outside body".into()))
}

fn encoded(data: &[u8]) -> Result<Vec<u8>, CurlError> {
    let mut out = Vec::new();
    let value = if let Some(eq) = data.iter().position(|&b| b == b'=') {
        if eq > 0 {
            out.extend_from_slice(&data[..=eq]);
        }
        &data[eq + 1..]
    } else if data.contains(&b'@') {
        return Err(CurlError::InvalidData(
            "file references are unsupported".into(),
        ));
    } else {
        data
    };
    for &b in value {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b);
        } else {
            out.extend_from_slice(format!("%{b:02X}").as_bytes());
        }
    }
    Ok(out)
}

fn multipart(forms: Vec<(String, Vec<u8>)>, boundary: &str) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in forms {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n")
                .as_bytes(),
        );
        body.extend(value);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

/// Parse one HTTP(S) transfer. File references are rejected, including
/// multipart uploads. Redirect, TLS and version preferences are metadata
/// for the caller. The wire message uses the shared HTTP/1.x representation.
pub fn parse_curl(input: &str) -> Result<CurlRequest, CurlError> {
    let tokens = shell_tokenize(input)?;
    let mut stdin = shell::inline_stdin(&tokens)?;
    let mut i = if stdin.is_some() {
        5
    } else {
        usize::from(tokens.first().is_some_and(|t| t == b"curl"))
    };
    if i == tokens.len() {
        return Err(CurlError::Empty);
    }
    let mut url = None;
    let mut method = None;
    let mut request_target = None;
    let mut headers = crate::net::HeaderList::default();
    let mut suppressed = Vec::new();
    let mut defaults = crate::net::HeaderList::default();
    let mut cookies = Vec::new();
    let mut parts = Vec::new();
    let mut json: Option<Vec<u8>> = None;
    let mut forms = Vec::new();
    let (mut head, mut get, mut follow, mut insecure, mut positional) =
        (false, false, false, false, false);
    let mut version = "HTTP/1.1";
    while i < tokens.len() {
        let position = i;
        let token = &tokens[i][..];
        i += 1;
        if positional || !token.starts_with(b"-") {
            if url.replace(text(token)?).is_some() {
                return Err(CurlError::InvalidUrl("multiple URLs".into()));
            }
            continue;
        }
        if token == b"--" {
            positional = true;
            continue;
        }
        let (opt, attached) = if token.starts_with(b"--") {
            if let Some(eq) = token.iter().position(|&b| b == b'=') {
                (text(&token[..eq])?, Some(&token[eq + 1..]))
            } else {
                (text(token)?, None)
            }
        } else {
            let mut j = 1;
            while j < token.len() && b"IGkLsSvifN".contains(&token[j]) {
                match token[j] {
                    b'I' => head = true,
                    b'G' => get = true,
                    b'k' => insecure = true,
                    b'L' => follow = true,
                    // Output options (-s -S -v -i -f -N) do not change the request.
                    _ => {}
                }
                j += 1;
            }
            if j == token.len() && j > 1 {
                continue;
            }
            if token.get(j).is_some_and(|c| b"XHdFubAe".contains(c)) {
                let short = text(&token[j..=j])?;
                (short, (j + 1 < token.len()).then_some(&token[j + 1..]))
            } else {
                (text(token)?, None)
            }
        };
        let unsupported = || {
            CurlError::Unsupported(UnsupportedOption {
                option: String::from_utf8_lossy(token).into_owned(),
                position,
            })
        };
        let mut value = || {
            if let Some(data) = attached {
                return Ok(data);
            }
            let data = tokens.get(i).ok_or_else(|| CurlError::MissingValue {
                option: if opt.len() == 1 {
                    format!("-{opt}")
                } else {
                    opt.into()
                },
                position,
            })?;
            i += 1;
            Ok(&data[..])
        };
        match opt {
            "X" | "--request" => method = Some(text(value()?)?),
            "--request-target" => request_target = Some(text(value()?)?),
            "H" | "--header" => {
                let h = text(value()?)?;
                if let Some((name, v)) = h.split_once(':') {
                    if http::HeaderName::from_bytes(name.as_bytes()).is_err() {
                        return Err(CurlError::InvalidHeader(name.into()));
                    }
                    if v.trim().is_empty() {
                        suppressed.push(name.to_ascii_lowercase());
                    } else {
                        headers.append(name, v.trim());
                    }
                } else if let Some(n) = h.strip_suffix(';') {
                    headers.append(n, "");
                } else {
                    return Err(CurlError::InvalidHeader(h.into()));
                }
            }
            "d" | "--data" | "--data-raw" | "--data-binary" | "--data-urlencode" => {
                let data = value()?;
                if opt == "--data-binary"
                    && data == b"@-"
                    && let Some(bytes) = stdin.take()
                {
                    parts.push(bytes);
                    continue;
                }
                if opt != "--data-raw" && data.starts_with(b"@") {
                    return Err(CurlError::InvalidData(
                        "file references are unsupported".into(),
                    ));
                }
                parts.push(if opt == "--data-urlencode" {
                    encoded(data)?
                } else {
                    data.to_vec()
                });
            }
            "--json" => {
                let data = value()?;
                if data.starts_with(b"@") {
                    return Err(CurlError::InvalidData(
                        "file references are unsupported".into(),
                    ));
                }
                // Repeated --json values are joined without a separator.
                json.get_or_insert_default().extend_from_slice(data);
            }
            "F" | "--form" => {
                let data = value()?;
                let eq = data
                    .iter()
                    .position(|&b| b == b'=')
                    .ok_or_else(|| CurlError::InvalidData("expected name=value".into()))?;
                let name = text(&data[..eq])?;
                let data = &data[eq + 1..];
                if name.contains(['\r', '\n', '"', '\\'])
                    || matches!(data.first(), Some(b'@' | b'<'))
                {
                    return Err(CurlError::InvalidData(
                        "expected an inline form field".into(),
                    ));
                }
                forms.push((name.to_owned(), data.to_vec()));
            }
            "u" | "--user" => {
                let user = value()?;
                let encoded = base64::engine::general_purpose::STANDARD.encode(user);
                defaults.set("Authorization", format!("Basic {encoded}"));
            }
            "b" | "--cookie" => {
                let cookie = text(value()?)?;
                if !cookie.contains('=') {
                    return Err(CurlError::InvalidData("expected inline cookies".into()));
                }
                cookies.push(cookie);
            }
            "A" | "--user-agent" => defaults.set("User-Agent", text(value()?)?),
            "e" | "--referer" => defaults.set("Referer", text(value()?)?),
            "--url" => {
                if url.replace(text(value()?)?).is_some() {
                    return Err(CurlError::InvalidUrl("multiple URLs".into()));
                }
            }
            _ if attached.is_some() => return Err(unsupported()),
            "--head" => head = true,
            "--get" => get = true,
            "--compressed" => defaults.set("Accept-Encoding", "gzip, deflate, br"),
            "--insecure" => insecure = true,
            "--location" => follow = true,
            "--http1.1" => version = "HTTP/1.1",
            "--http2" => version = "HTTP/2",
            "--globoff" | "--silent" | "--show-error" | "--verbose" | "--include" | "--fail"
            | "--no-buffer" => {}
            _ => return Err(unsupported()),
        }
    }
    if stdin.is_some() {
        return Err(CurlError::InvalidData("expected --data-binary @-".into()));
    }
    let raw_url = url.ok_or_else(|| CurlError::InvalidUrl("missing URL".into()))?;
    let url = Url::parse(raw_url).map_err(|e| CurlError::InvalidUrl(e.to_string()))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(CurlError::InvalidUrl(
            "expected HTTP(S) URL without credentials".into(),
        ));
    }
    let host = url
        .host()
        .ok_or_else(|| CurlError::InvalidUrl("missing host".into()))?;
    let target = Target::new(
        match host {
            url::Host::Ipv6(ip) => ip.to_string(),
            _ => host.to_string(),
        },
        url.port_or_known_default().unwrap(),
        url.scheme() == "https",
    );
    let mut path = url[Position::BeforePath..Position::AfterQuery].to_owned();
    if headers.get("host").is_none() && !suppressed.iter().any(|n| n == "host") {
        headers.0.insert(
            0,
            (
                "Host".into(),
                url[Position::BeforeHost..Position::AfterPort].into(),
            ),
        );
    }
    if !cookies.is_empty() {
        defaults.set("Cookie", cookies.join("; "));
    }
    if let Some(json) = json {
        if !parts.is_empty() {
            return Err(CurlError::InvalidData("conflicting body options".into()));
        }
        parts.push(json);
        defaults.set("Content-Type", "application/json");
        defaults.set("Accept", "application/json");
    }
    let has_data = !parts.is_empty();
    let has_forms = !forms.is_empty();
    if has_forms && (get || head || has_data) || head && has_data && !get {
        return Err(CurlError::InvalidData("conflicting body options".into()));
    }
    let mut body = parts.join(&b'&');
    if get && !body.is_empty() {
        if url.query().is_none() {
            path.push('?');
        } else if !path.ends_with('?') {
            path.push('&');
        }
        path.push_str(text(&body)?);
        body.clear();
    }
    if has_forms {
        let boundary = format!("------------------------{:032x}", rand::random::<u128>());
        let content_type = format!("multipart/form-data; boundary={boundary}");
        if let Some(v) = headers.get("content-type") {
            if !v.eq_ignore_ascii_case("multipart/form-data") {
                return Err(CurlError::InvalidData(
                    "conflicting multipart content type or boundary".into(),
                ));
            }
            headers.set("Content-Type", content_type);
        } else {
            defaults.set("Content-Type", content_type);
        }
        body = multipart(forms, &boundary);
    } else if has_data && !get && defaults.get("content-type").is_none() {
        defaults.set("Content-Type", "application/x-www-form-urlencoded");
    }
    if (has_forms || has_data && !get) && headers.get("transfer-encoding").is_none() {
        defaults.set("Content-Length", body.len().to_string());
    }
    for (name, value) in defaults.0 {
        if headers.get(&name).is_none() && !suppressed.contains(&name.to_ascii_lowercase()) {
            headers.append(name, value);
        }
    }
    for (n, v) in headers.iter() {
        if http::HeaderName::from_bytes(n.as_bytes()).is_err()
            || http::HeaderValue::from_bytes(v.as_bytes()).is_err()
        {
            return Err(CurlError::InvalidHeader(n.into()));
        }
    }
    let method = method.unwrap_or(if head {
        "HEAD"
    } else if has_forms || has_data && !get {
        "POST"
    } else {
        "GET"
    });
    let path = request_target.unwrap_or(&path);
    if http::Method::from_bytes(method.as_bytes()).is_err()
        || path.is_empty()
        || path
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(CurlError::InvalidData("invalid request line".into()));
    }
    let request = ParsedRequest {
        method: method.into(),
        target: path.into(),
        version: "HTTP/1.1".into(),
        headers,
        body,
    };
    Ok(CurlRequest {
        target,
        raw: request.to_bytes(),
        method: method.into(),
        follow_redirects: follow,
        ignore_tls_errors: insecure,
        http_version: version.into(),
    })
}

/// Copy as Bash words, preserving explicit headers, request targets and body
/// bytes on reimport. Bash cannot pass NULs in argv, so these bodies use
/// a literal hex stream on stdin. The importer recognizes only that exact
/// printf format as data, without executing any commands.
pub fn copy_as_curl(request: &ParsedRequest, target: &Target) -> String {
    let mut target = target.clone();
    if target.host.contains(':') && !target.host.starts_with('[') {
        target.host = format!("[{}]", target.host);
    }
    let origin = target.origin();
    // With -X HEAD curl waits for the body the response headers announce.
    let mut command = if request.method == "HEAD" && request.body.is_empty() {
        "curl --globoff --head ".to_string()
    } else {
        format!("curl --globoff -X {} ", quote(&request.method))
    };
    if request.version.starts_with("HTTP/2") {
        command.push_str("--http2 ");
    }
    let url = format!("{origin}{}", request.target);
    if request.target.starts_with('/')
        && Url::parse(&url)
            .is_ok_and(|u| u[Position::BeforePath..Position::AfterQuery] == request.target)
    {
        command.push_str(&quote(&url));
    } else {
        command.push_str(&format!(
            "{} --request-target {}",
            quote(&origin),
            quote(&request.target)
        ));
    }
    for (n, v) in request.headers.iter() {
        let h = if v.is_empty() {
            format!("{n};")
        } else {
            format!("{n}: {v}")
        };
        command.push_str(&format!(" -H {}", quote(&h)));
    }
    // Headers curl would add on its own. It must still compute a length, or
    // the origin never reads the body.
    for name in ["Host", "Content-Type"] {
        if request.headers.get(name).is_none() && (name == "Host" || !request.body.is_empty()) {
            command.push_str(&format!(" -H '{name}:'"));
        }
    }
    if request.body.contains(&0) {
        let hex = shell::hex_body(&request.body);
        return format!("printf '%b' '{hex}' | {command} --data-binary @-");
    }
    if !request.body.is_empty() {
        command.push_str(" --data-raw ");
        command.push_str(&shell::body(&request.body));
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn words_are_bytes_and_never_expanded() {
        assert_eq!(
            shell_tokenize("curl \\\r\n  'café'\" x\" \\  $'\\x00\\377\\n\\u2603' '' \"\\q$key\"")
                .unwrap(),
            [
                b"curl".as_slice(),
                "café x".as_bytes(),
                b" ",
                b"\0\xff\n\xe2\x98\x83",
                b"",
                b"\\q$key"
            ]
        );
        assert!(shell_tokenize("'unclosed").is_err());
        assert!(shell_tokenize("oops\\").is_err());
        assert!(shell_tokenize("$'\\Uffffffff'").is_err());
    }
    #[test]
    fn options_and_overrides() {
        let c=parse_curl("curl -kL -XPUT --url=https://[::1]:8443/path?q=1#frag -H'X-A: v' -u a:b -b a=b -b c=d -A agent -e ref --compressed --http2 -d a=1 --data-urlencode 'q=á b' --data-raw @foo").unwrap();
        assert_eq!(c.target, Target::new("::1", 8443, true));
        assert!(c.ignore_tls_errors && c.follow_redirects);
        assert_eq!(c.http_version, "HTTP/2");
        let req = c.parsed().unwrap();
        assert_eq!(req.method, "PUT");
        assert_eq!(req.target, "/path?q=1");
        assert_eq!(req.body, b"a=1&q=%C3%A1%20b&@foo");
        for (n, v) in [
            ("Host", "[::1]:8443"),
            ("Cookie", "a=b; c=d"),
            ("Authorization", "Basic YTpi"),
            ("User-Agent", "agent"),
            ("Referer", "ref"),
            ("X-A", "v"),
            ("Accept-Encoding", "gzip, deflate, br"),
        ] {
            assert_eq!(req.headers.get(n), Some(v));
        }
        let restored: CurlRequest =
            serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).unwrap();
        assert_eq!(restored, c);
    }
    #[test]
    fn get_head_and_empty_post() {
        let req = parse_curl("curl -IG --data a=1 -d b=2 http://x/?z=3 --http1.1")
            .unwrap()
            .parsed()
            .unwrap();
        assert_eq!(req.method, "HEAD");
        assert_eq!(req.target, "/?z=3&a=1&b=2");
        assert!(req.body.is_empty());
        let req = parse_curl("curl http://x -d ''").unwrap().parsed().unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.headers.get("content-length"), Some("0"));
    }
    #[test]
    fn multipart_inline() {
        let req =
            parse_curl("curl http://x -H 'Content-Type: multipart/form-data' -F 'x=a b' -Fy=c")
                .unwrap()
                .parsed()
                .unwrap();
        let boundary = req
            .headers
            .get("content-type")
            .unwrap()
            .split_once("boundary=")
            .unwrap()
            .1;
        assert_eq!(req.body,format!("--{boundary}\r\nContent-Disposition: form-data; name=\"x\"\r\n\r\na b\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"y\"\r\n\r\nc\r\n--{boundary}--\r\n").as_bytes());
    }
    #[test]
    fn rejects_ambiguous_or_external_inputs() {
        for s in [
            "curl file:///x",
            "curl https://x -F a=@file",
            "curl https://x -d @file",
            "curl https://x -b file",
            "curl https://x -H $'a: b\\nZ: 1'",
            "curl http://x https://y",
            "curl -H",
        ] {
            assert!(parse_curl(s).is_err(), "{s}");
        }
        assert!(matches!(
            parse_curl("curl  -L  --wat https://x"),
            Err(CurlError::Unsupported(UnsupportedOption {
                position: 2,
                ..
            }))
        ));
    }
    #[test]
    fn literal_stdin_is_not_a_general_pipeline() {
        let cmd = r"printf '%b' '\x00\xff\x41' | curl https://x --data-binary @-";
        let req = parse_curl(cmd).unwrap().parsed().unwrap();
        assert_eq!(req.body, b"\0\xffA");
        assert!(
            copy_as_curl(&req, &Target::new("x", 443, true))
                .starts_with(r"printf '%b' '\x00\xff\x41' | curl ")
        );
        assert!(parse_curl(&cmd.replace("printf", "echo")).is_err());
        assert!(parse_curl(&cmd.replace(r"\xff", "abc")).is_err());
        assert!(parse_curl("curl https://x --data-binary @-").is_err());
        assert_eq!(
            parse_curl("curl https://x --data-binary $'\\xff\\xfe'")
                .unwrap()
                .parsed()
                .unwrap()
                .body,
            b"\xff\xfe"
        );
    }

    #[test]
    fn roundtrip_with_custom_host_duplicates_and_binary() {
        let target = Target::new("::1", 8080, false);
        for body in [b"@'a\\b".as_slice(), b"\x80\xff", b"\xff\0\n'\\", b""] {
            let mut r = ParsedRequest::parse(
                b"GET /a/../b?x=%22 HTTP/1.1\r\nX: a'b\\c\r\nx: \r\nHost: override\r\n\r\n",
            )
            .unwrap();
            r.body = body.to_vec();
            let command = copy_as_curl(&r, &target);
            let result = parse_curl(&command).unwrap();
            // The origin needs a length to read the body.
            r.fix_content_length();
            assert_eq!(result.target, target);
            assert_eq!(result.parsed().unwrap(), r);
        }
    }

    #[test]
    fn json_and_output_options_import() {
        let c = parse_curl("curl -sSi https://a.test/x --json '{\"a\":1}' --fail").unwrap();
        let request = c.parsed().unwrap();
        assert_eq!(
            (request.method.as_str(), &request.body[..]),
            ("POST", &b"{\"a\":1}"[..])
        );
        assert_eq!(
            request.headers.get("content-type"),
            Some("application/json")
        );
        assert_eq!(request.headers.get("content-length"), Some("7"));
        assert!(parse_curl("curl https://a.test --json 1 -d 2").is_err());
    }

    #[test]
    fn copied_bodies_keep_a_length_and_head_does_not_wait() {
        let target = Target::new("a.test", 80, false);
        let post = ParsedRequest::parse(b"POST / HTTP/1.1\r\nHost: a.test\r\n\r\nbody").unwrap();
        let command = copy_as_curl(&post, &target);
        assert!(!command.contains("Content-Length"), "{command}");
        let head = ParsedRequest::parse(b"HEAD / HTTP/1.1\r\nHost: a.test\r\n\r\n").unwrap();
        assert!(copy_as_curl(&head, &target).starts_with("curl --globoff --head '"));
    }
}
