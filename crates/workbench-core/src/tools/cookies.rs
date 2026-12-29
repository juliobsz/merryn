//! Identity-isolated RFC 6265 cookie storage for HTTP clients.
//!
//! The clock returns Unix seconds and is never persisted. Serialization
//! includes session cookies and values, so protect the serialized jar.
//! No public-suffix database or browser SameSite context is assumed.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use url::{Host, Url};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CookieKey {
    pub name: String,
    pub domain: String,
    pub path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Cookie {
    pub key: CookieKey,
    pub value: String,
    pub host_only: bool,
    pub secure: bool,
    pub http_only: bool,
    pub expires: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CookieError {
    InvalidOrigin,
    InvalidPair,
    DomainMismatch,
    NotFound,
}

impl std::fmt::Display for CookieError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidOrigin => "expected HTTP(S) URL with a host",
            Self::InvalidPair => "invalid cookie name or value",
            Self::DomainMismatch => "cookie domain does not match the origin",
            Self::NotFound => "cookie not found or expired",
        })
    }
}
impl std::error::Error for CookieError {}

type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;
fn system_clock() -> Clock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64
    })
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CookieJar {
    // Insertion order breaks ties between equal path lengths.
    identities: BTreeMap<String, Vec<Cookie>>,
    #[serde(skip, default = "system_clock")]
    clock: Clock,
}

impl Default for CookieJar {
    fn default() -> Self {
        Self {
            identities: BTreeMap::new(),
            clock: system_clock(),
        }
    }
}

fn origin(url: &Url) -> Result<&str, CookieError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(CookieError::InvalidOrigin);
    }
    url.host_str().ok_or(CookieError::InvalidOrigin)
}

fn domain_match(host: &str, domain: &str) -> bool {
    host == domain
        // Without a suffix database reject at least single-label parents.
        || (domain.contains('.') && host.parse::<std::net::IpAddr>().is_err()
            && !host.starts_with('[')
            && host.strip_suffix(domain).is_some_and(|p| p.ends_with('.')))
}

fn default_path(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some((p, _)) if !p.is_empty() => p,
        _ => "/",
    }
}

fn path_match(path: &str, base: &str) -> bool {
    path == base
        || path
            .strip_prefix(base)
            .is_some_and(|tail| base.ends_with('/') || tail.starts_with('/'))
}

/// Servers send names and values outside the RFC 6265 grammar (spaces,
/// commas, quotes, JSON, `name[key]`), and user agents keep them (section
/// 5.2). Only what would break the `Cookie` header is refused.
fn valid_value(value: &str) -> bool {
    !value.contains(|c: char| c == ';' || c.is_control())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('=') && valid_value(name)
}

impl Cookie {
    fn alive(&self, now: i64) -> bool {
        self.expires.is_none_or(|t| t > now)
    }

    fn parse(url: &Url, header: &str, now: i64) -> Result<Self, CookieError> {
        let host = origin(url)?;
        if header.contains(['\r', '\n', '\0']) {
            return Err(CookieError::InvalidPair);
        }
        let mut items = header.split(';');
        let (name, value) = items
            .next()
            .unwrap_or_default()
            .split_once('=')
            .ok_or(CookieError::InvalidPair)?;
        let (name, value) = (name.trim(), value.trim());
        if !valid_name(name) || !valid_value(value) {
            return Err(CookieError::InvalidPair);
        }
        let mut cookie = Self {
            key: CookieKey {
                name: name.into(),
                domain: host.into(),
                path: default_path(url.path()).into(),
            },
            value: value.into(),
            host_only: true,
            secure: false,
            http_only: false,
            expires: None,
        };
        let mut age = None;
        for item in items {
            let (n, v) = item.split_once('=').unwrap_or((item, ""));
            let v = v.trim();
            match n.trim().to_ascii_lowercase().as_str() {
                "secure" => cookie.secure = true,
                "httponly" => cookie.http_only = true,
                "domain" if !v.is_empty() && !v.ends_with('.') => {
                    let domain = v.strip_prefix('.').unwrap_or(v);
                    let parsed = Host::parse(domain).map_err(|_| CookieError::DomainMismatch)?;
                    // URL parsers also accept abbreviated IPv4 forms. An
                    // attribute must match the canonical address literally.
                    if !matches!(parsed, Host::Domain(_)) && !domain.eq_ignore_ascii_case(host) {
                        return Err(CookieError::DomainMismatch);
                    }
                    let domain = parsed.to_string();
                    if domain.is_empty() || domain.starts_with('.') || !domain_match(host, &domain)
                    {
                        return Err(CookieError::DomainMismatch);
                    }
                    cookie.key.domain = domain;
                    cookie.host_only = false;
                }
                "path" => {
                    cookie.key.path = if v.starts_with('/') {
                        v
                    } else {
                        default_path(url.path())
                    }
                    .into()
                }
                "expires" => {
                    if let Some(date) = parse_date(v) {
                        cookie.expires = Some(date);
                    }
                }
                "max-age" => {
                    let digits = v.strip_prefix('-').unwrap_or(v);
                    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                        age = Some(if v.starts_with('-') {
                            0
                        } else {
                            digits.parse().unwrap_or(i64::MAX)
                        });
                    }
                }
                _ => {}
            }
        }
        if let Some(seconds) = age {
            cookie.expires = Some(now.saturating_add(seconds));
        }
        Ok(cookie)
    }
}

impl CookieJar {
    pub fn with_clock(clock: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        Self {
            identities: BTreeMap::new(),
            clock: Arc::new(clock),
        }
    }

    /// Apply a single Set-Cookie value. Expired replacements delete the
    /// matching tuple. A live replacement preserves its creation order.
    pub fn ingest(&mut self, identity: &str, url: &Url, header: &str) -> Result<(), CookieError> {
        let now = (self.clock)();
        let cookie = Cookie::parse(url, header, now)?;
        if !cookie.alive(now) {
            self.delete(identity, &cookie.key);
            return Ok(());
        }
        let rows = self.identities.entry(identity.into()).or_default();
        rows.retain(|c| c.alive(now));
        if let Some(row) = rows.iter_mut().find(|c| c.key == cookie.key) {
            *row = cookie;
        } else {
            rows.push(cookie);
        }
        Ok(())
    }

    pub fn list(&self, identity: &str) -> Vec<&Cookie> {
        let now = (self.clock)();
        self.identities
            .get(identity)
            .into_iter()
            .flatten()
            .filter(|c| c.alive(now))
            .collect()
    }

    /// Return the Cookie header value, omitting the header when empty.
    pub fn cookie_header(&self, identity: &str, url: &Url) -> Option<String> {
        let host = origin(url).ok()?;
        let mut rows = self.list(identity);
        rows.retain(|c| {
            (!c.secure || url.scheme() == "https")
                && path_match(url.path(), &c.key.path)
                && (host == c.key.domain || !c.host_only && domain_match(host, &c.key.domain))
                && valid_value(&c.value)
                && valid_name(&c.key.name)
        });
        rows.sort_by_key(|c| std::cmp::Reverse(c.key.path.len()));
        (!rows.is_empty()).then(|| {
            rows.iter()
                .map(|c| format!("{}={}", c.key.name, c.value))
                .collect::<Vec<_>>()
                .join("; ")
        })
    }

    pub fn edit(
        &mut self,
        identity: &str,
        key: &CookieKey,
        value: &str,
    ) -> Result<(), CookieError> {
        if !valid_value(value) {
            return Err(CookieError::InvalidPair);
        }
        let now = (self.clock)();
        let row = self
            .identities
            .get_mut(identity)
            .into_iter()
            .flatten()
            .find(|c| &c.key == key && c.alive(now))
            .ok_or(CookieError::NotFound)?;
        row.value = value.to_owned();
        Ok(())
    }

    pub fn delete(&mut self, identity: &str, key: &CookieKey) -> bool {
        let Some(rows) = self.identities.get_mut(identity) else {
            return false;
        };
        let before = rows.len();
        rows.retain(|c| &c.key != key);
        let removed = before != rows.len();
        if rows.is_empty() {
            self.identities.remove(identity);
        }
        removed
    }
}

// RFC 6265 §5.1.1 uses tokens, including obsolete RFC 850 and asctime dates.
fn parse_date(date: &str) -> Option<i64> {
    let mut time = None;
    let mut day = None;
    let mut month = None;
    let mut year = None;
    for token in date
        .split(|c: char| matches!(c,'\t'|' '..='/'|';'..='@'|'['..='\x60'|'{'..='~'))
        .filter(|t| !t.is_empty())
    {
        if time.is_none() && token.contains(':') {
            let mut fields = token.split(':');
            let mut part = || {
                let s = fields.next()?;
                if !(1..=2).contains(&s.len()) {
                    return None;
                }
                s.parse::<i64>().ok()
            };
            if let (Some(h), Some(m), Some(s)) = (part(), part(), part())
                && fields.next().is_none()
            {
                time = Some((h, m, s));
                continue;
            }
        }
        if day.is_none()
            && token.len() <= 2
            && let Ok(d) = token.parse::<i64>()
        {
            day = Some(d);
            continue;
        }
        if month.is_none()
            && let Some(prefix) = token.get(..3)
            && let Some(m) = [
                "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
            ]
            .iter()
            .position(|v| prefix.eq_ignore_ascii_case(v))
        {
            month = Some(m);
            continue;
        }
        if year.is_none() && (2..=4).contains(&token.len()) {
            year = token.parse::<i64>().ok();
        }
    }
    let (h, m, s) = time?;
    let (day, month, year) = (day?, month?, year?);
    let year = match year {
        0..=69 => year + 2000,
        70..=99 => year + 1900,
        _ => year,
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let lengths = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if year < 1601 || day < 1 || day > lengths[month] || h > 23 || m > 59 || s > 59 {
        return None;
    }
    let through = |y: i64| 365 * y + y / 4 - y / 100 + y / 400;
    let days = through(year - 1) - through(1969) + lengths[..month].iter().sum::<i64>() + day - 1;
    Some(((days * 24 + h) * 60 + m) * 60 + s)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn host_domain_secure_and_path_boundaries() {
        let mut jar = CookieJar::default();
        let base = url("https://a.example.test/app/login");
        jar.ingest("a", &base, "id=a; Secure; HttpOnly").unwrap();
        jar.ingest("a", &base, "id=b; Domain=.EXAMPLE.test; Path=/")
            .unwrap();
        assert!(jar.list("a")[0].http_only);
        for (u, expected) in [
            ("https://a.example.test/app", "id=a; id=b"),
            ("https://a.example.test/app/abc", "id=a; id=b"),
            ("http://a.example.test/app/", "id=b"),
            ("https://a.example.test/apple", "id=b"),
            ("https://b.a.example.test/app", "id=b"),
            ("https://example.test/", "id=b"),
        ] {
            assert_eq!(
                jar.cookie_header("a", &url(u)).as_deref(),
                Some(expected),
                "{u}"
            );
        }
        assert!(
            jar.cookie_header("a", &url("https://badexample.test/"))
                .is_none()
        );
        assert!(jar.cookie_header("b", &base).is_none());
        assert_eq!(
            jar.ingest("a", &base, "x=1; Domain=ample.test"),
            Err(CookieError::DomainMismatch)
        );
        assert!(
            jar.ingest("a", &url("http://127.0.0.1/"), "x=1; Domain=0.0.1")
                .is_err()
        );
    }

    #[test]
    fn max_age_precedes_expires_and_deletes() {
        use std::sync::atomic::{AtomicI64, Ordering};
        let now = Arc::new(AtomicI64::new(10));
        let copy = now.clone();
        let mut jar = CookieJar::with_clock(move || copy.load(Ordering::SeqCst));
        let u = url("http://x.test/");
        jar.ingest(
            "a",
            &u,
            "x=1; Max-Age=5; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
        )
        .unwrap();
        jar.ingest("a", &u, "y=2; Expires=Thu, 01 Jan 1970 00:00:16 GMT")
            .unwrap();
        assert_eq!(jar.list("a").len(), 2);
        now.store(15, Ordering::SeqCst);
        assert_eq!(jar.cookie_header("a", &u).as_deref(), Some("y=2"));
        jar.ingest("a", &u, "y=deleted; Max-Age=-1").unwrap();
        assert!(jar.list("a").is_empty());
    }

    #[test]
    fn rejects_broad_domains_and_invalid_pairs() {
        let mut jar = CookieJar::default();
        for header in [
            "x=1; Domain=com",
            "x=1; Domain=evil.com",
            "=nameless",
            "no pair",
            "x=1\r\nY: z",
        ] {
            assert!(
                jar.ingest("a", &url("https://example.com/"), header)
                    .is_err()
            );
        }
        let ip = url("https://127.0.0.1/");
        assert!(jar.ingest("a", &ip, "x=1; Domain=127.1").is_err());
        jar.ingest("a", &ip, "x=1; Domain=127.0.0.1").unwrap();
        assert_eq!(jar.cookie_header("a", &ip).as_deref(), Some("x=1"));
    }

    #[test]
    fn dates() {
        for d in [
            "Sun, 06 Nov 1994 08:49:37 GMT",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
        ] {
            assert_eq!(parse_date(d), Some(784111777));
        }
        assert!(parse_date("29 Feb 1900 00:00:00").is_none());
        assert!(parse_date("29 Feb 2000 00:00:00").is_some());
        assert!(parse_date("99 Feb 2000 00:00:00").is_none());
        assert!(parse_date("1 Jan 1969 24:00:00").is_none());
    }

    #[test]
    fn replacement_edit_delete_and_serde() {
        let u = url("https://x.test/");
        let mut jar = CookieJar::default();
        for v in ["a=1", "b=2", "a=3"] {
            jar.ingest("user", &u, v).unwrap();
        }
        let mut jar: CookieJar =
            serde_json::from_slice(&serde_json::to_vec(&jar).unwrap()).unwrap();
        let key = jar.list("user")[0].key.clone();
        assert_eq!(jar.cookie_header("user", &u).as_deref(), Some("a=3; b=2"));
        assert!(jar.edit("user", &key, "v;\r\nX: a").is_err());
        jar.edit("user", &key, "\"changed\"").unwrap();
        assert_eq!(
            jar.cookie_header("user", &u).as_deref(),
            Some("a=\"changed\"; b=2")
        );
        assert!(!jar.delete("other", &key));
        assert!(jar.delete("user", &key));
        assert_eq!(jar.cookie_header("user", &u).as_deref(), Some("b=2"));
    }

    #[test]
    fn keeps_cookies_browsers_keep() {
        let url: Url = "https://a.test/".parse().unwrap();
        let mut jar = CookieJar::default();
        for cookie in ["a=b c,d", "cart[0]=x", "j={\"k\":\"v\"}"] {
            jar.ingest("i", &url, cookie).unwrap();
        }
        assert_eq!(
            jar.cookie_header("i", &url).unwrap(),
            "a=b c,d; cart[0]=x; j={\"k\":\"v\"}"
        );
        for bad in ["=x", "a=b\u{1}"] {
            assert!(jar.ingest("i", &url, bad).is_err());
        }
    }
}
