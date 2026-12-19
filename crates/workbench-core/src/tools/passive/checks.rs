//! Conservative policy checks. Findings are observations, with fixed evidence
//! labels in place of captured cookie, URL, or personally identifying values.

use super::{Check, Exchange, Finding, Incomplete, Part, Severity};
use crate::tools::findings::{Confidence, Evidence};
use regex::bytes::Regex;
use std::sync::LazyLock;

#[derive(Clone, Copy)]
pub(super) struct Builtin {
    id: &'static str,
    title: &'static str,
    severity: Severity,
    remediation: &'static str,
    inspect: fn(&Exchange<'_>) -> Result<Option<Evidence>, Incomplete>,
}

impl Check for Builtin {
    fn id(&self) -> &str {
        self.id
    }
    fn evaluate(&self, x: &Exchange<'_>) -> Result<Vec<Finding>, Incomplete> {
        let Some(e) = (self.inspect)(x)? else {
            return Ok(vec![]);
        };
        let mut f = x.finding(self.id, "1", self.title, self.severity);
        f.description.clone_from(&e.snippet);
        f.remediation = self.remediation.into();
        f.cwe = match self.id {
            "header.hsts" => Some(319),
            "header.frames" => Some(1021),
            "cors.credentials" => Some(942),
            "privacy.url" => Some(598),
            "privacy.email" | "privacy.card" => Some(359),
            "html.password-transport" => Some(523),
            "html.mixed-content" => Some(311),
            _ => None,
        };
        f.confidence = match e.part {
            Part::ResponseBody => Confidence::Medium,
            _ => Confidence::High,
        };
        f.evidence.push(e);
        Ok(vec![f])
    }
}

use Severity::{Info, Low, Medium};
pub(super) const BUILTINS: &[Builtin] = &[
    Builtin {
        id: "header.csp",
        title: "Missing or permissive script policy",
        severity: Low,
        remediation: "Use a restrictive script-src with nonces or hashes and a default-src fallback.",
        inspect: csp,
    },
    Builtin {
        id: "header.hsts",
        title: "Missing or short HTTPS persistence policy",
        severity: Low,
        remediation: "After validating HTTPS coverage, send Strict-Transport-Security with at least six months of max-age.",
        inspect: hsts,
    },
    Builtin {
        id: "header.nosniff",
        title: "MIME sniffing protection missing",
        severity: Low,
        remediation: "Send X-Content-Type-Options with the value nosniff.",
        inspect: nosniff,
    },
    Builtin {
        id: "header.frames",
        title: "Missing frame embedding restrictions",
        severity: Low,
        remediation: "Set CSP frame-ancestors to the intended embedding origins.",
        inspect: frames,
    },
    Builtin {
        id: "header.referrer",
        title: "Missing or permissive referrer policy",
        severity: Info,
        remediation: "Set Referrer-Policy to strict-origin-when-cross-origin or a stricter policy.",
        inspect: referrer,
    },
    Builtin {
        id: "cookie.flags",
        title: "Cookie attributes need review",
        severity: Low,
        remediation: "Set Secure, an explicit SameSite policy and HttpOnly where script access is unnecessary.",
        inspect: cookies,
    },
    Builtin {
        id: "cors.credentials",
        title: "Credentialed CORS with wildcard or null origin",
        severity: Medium,
        remediation: "Allow only explicitly trusted origins. Browsers reject a wildcard for credentialed access.",
        inspect: cors,
    },
    Builtin {
        id: "cache.private",
        title: "Personalized content explicitly marked public",
        severity: Medium,
        remediation: "Use Cache-Control private or no-store for personalized responses.",
        inspect: cache,
    },
    Builtin {
        id: "content.type",
        title: "Missing, conflicting or invalid media type",
        severity: Low,
        remediation: "Send a single valid Content-Type describing the representation.",
        inspect: content_type,
    },
    Builtin {
        id: "privacy.url",
        title: "Sensitive URL field",
        severity: Medium,
        remediation: "Remove user information and sensitive parameters from URLs and access logs.",
        inspect: url_privacy,
    },
    Builtin {
        id: "privacy.email",
        title: "Possible personal email address in response",
        severity: Info,
        remediation: "Confirm that publishing email addresses is necessary and authorized.",
        inspect: email,
    },
    Builtin {
        id: "privacy.card",
        title: "Possible payment card data in response",
        severity: Medium,
        remediation: "Mask payment details and review retention controls.",
        inspect: card,
    },
    Builtin {
        id: "html.password-transport",
        title: "Password form uses cleartext transport",
        severity: Medium,
        remediation: "Serve the page and submit the form over HTTPS.",
        inspect: password_transport,
    },
    Builtin {
        id: "html.password-autocomplete",
        title: "Password purpose unspecified",
        severity: Info,
        remediation: "Use autocomplete current-password or new-password for password manager support.",
        inspect: password_autocomplete,
    },
    Builtin {
        id: "html.mixed-content",
        title: "Cleartext subresource on an HTTPS page",
        severity: Low,
        remediation: "Load resources over HTTPS.",
        inspect: mixed,
    },
];

fn html(x: &Exchange<'_>) -> bool {
    matches!(x.mime(), Some("text/html" | "application/xhtml+xml")) && has_entity(x)
}

fn has_entity(x: &Exchange<'_>) -> bool {
    x.response.status >= 200
        && !matches!(x.response.status, 204 | 205 | 304)
        && !x.request.method.eq_ignore_ascii_case("HEAD")
        && !x.response.body.is_empty()
}

fn header_issue(x: &Exchange<'_>, name: &str, description: &str) -> Option<Evidence> {
    let part = x
        .response_headers()
        .iter()
        .position(|(n, _)| n.eq_ignore_ascii_case(name))
        .map_or_else(
            || Part::MissingHeader(name.into()),
            |index| Part::ResponseHeader {
                name: name.into(),
                index,
            },
        );
    Some(x.evidence(part, description))
}

fn directive<'a>(policy: &'a str, name: &str) -> Option<Vec<&'a str>> {
    policy.split(';').find_map(|part| {
        let mut tokens = part.split_ascii_whitespace();
        tokens
            .next()?
            .eq_ignore_ascii_case(name)
            .then(|| tokens.collect())
    })
}

fn csp(x: &Exchange<'_>) -> Result<Option<Evidence>, Incomplete> {
    let name = "Content-Security-Policy";
    if !html(x)
        || x.response_headers().get_all(name).any(|p| {
            let Some(sources) = directive(p, "script-src").or_else(|| directive(p, "default-src"))
            else {
                return false;
            };
            let nonce_or_hash = sources
                .iter()
                .any(|s| s.starts_with("'nonce-") || s.starts_with("'sha"));
            !sources.iter().any(|s| {
                *s == "*"
                    || s.eq_ignore_ascii_case("'unsafe-eval'")
                    || (s.eq_ignore_ascii_case("'unsafe-inline'") && !nonce_or_hash)
                    || ["http:", "https:", "data:"]
                        .iter()
                        .any(|broad| s.eq_ignore_ascii_case(broad))
            })
        })
    {
        return Ok(None);
    }
    Ok(header_issue(
        x,
        name,
        "No restrictive script-src or default-src was observed.",
    ))
}

fn hsts(x: &Exchange<'_>) -> Result<Option<Evidence>, Incomplete> {
    let name = "Strict-Transport-Security";
    if x.url.scheme() != "https" || !matches!(x.url.host(), Some(url::Host::Domain(_))) {
        return Ok(None);
    }
    let ages: Vec<_> = x
        .response_headers()
        .get(name)
        .unwrap_or_default()
        .split(';')
        .filter_map(|s| s.split_once('='))
        .filter(|(k, _)| k.trim().eq_ignore_ascii_case("max-age"))
        .map(|(_, v)| v.trim().trim_matches('"').parse::<u64>())
        .collect();
    if matches!(&ages[..], [Ok(age)] if *age >= 15_552_000) {
        return Ok(None);
    }
    Ok(header_issue(
        x,
        name,
        "The HTTPS response lacks a valid HSTS max-age of at least 180 days.",
    ))
}

fn nosniff(x: &Exchange<'_>) -> Result<Option<Evidence>, Incomplete> {
    let name = "X-Content-Type-Options";
    if !has_entity(x)
        || x.response_headers()
            .get(name)
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("nosniff"))
    {
        return Ok(None);
    }
    Ok(header_issue(
        x,
        name,
        "The response does not explicitly disable MIME sniffing.",
    ))
}

fn frames(x: &Exchange<'_>) -> Result<Option<Evidence>, Incomplete> {
    if !html(x) {
        return Ok(None);
    }
    let mut has_policy = false;
    for policy in x.response_headers().get_all("content-security-policy") {
        if let Some(sources) = directive(policy, "frame-ancestors") {
            has_policy = true;
            if !sources
                .iter()
                .any(|s| matches!(*s, "*" | "http:" | "https:"))
            {
                return Ok(None);
            }
        }
    }
    let name = "X-Frame-Options";
    if has_policy {
        return Ok(header_issue(
            x,
            "Content-Security-Policy",
            "The frame-ancestors policy permits broad embedding.",
        ));
    }
    if x.response_headers().get(name).is_some_and(|s| {
        matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "deny" | "sameorigin"
        )
    }) {
        return Ok(None);
    }
    Ok(header_issue(
        x,
        name,
        "Neither a restrictive frame-ancestors policy nor a valid X-Frame-Options value was observed.",
    ))
}

fn referrer(x: &Exchange<'_>) -> Result<Option<Evidence>, Incomplete> {
    let name = "Referrer-Policy";
    let last = x
        .response_headers()
        .get_all(name)
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| {
            matches!(
                s.as_str(),
                "no-referrer"
                    | "no-referrer-when-downgrade"
                    | "same-origin"
                    | "origin"
                    | "strict-origin"
                    | "origin-when-cross-origin"
                    | "strict-origin-when-cross-origin"
                    | "unsafe-url"
            )
        })
        .last();
    if !html(x)
        || matches!(
            last.as_deref(),
            Some(
                "no-referrer" | "same-origin" | "strict-origin" | "strict-origin-when-cross-origin"
            )
        )
    {
        return Ok(None);
    }
    Ok(header_issue(
        x,
        name,
        "No explicit strict referrer policy was observed. Browser defaults vary.",
    ))
}

fn cookies(x: &Exchange<'_>) -> Result<Option<Evidence>, Incomplete> {
    let mut first = None;
    let mut missing = [false; 3];
    let mut affected = 0;
    for (index, (name, value)) in x.response_headers().iter().enumerate() {
        if !name.eq_ignore_ascii_case("set-cookie") {
            continue;
        }
        let mut secure = false;
        let mut http_only = false;
        let mut same_site = false;
        for attr in value.split(';').skip(1).map(str::trim) {
            let (key, v) = attr.split_once('=').unwrap_or((attr, ""));
            match key.trim().to_ascii_lowercase().as_str() {
                "secure" => secure = true,
                "httponly" => http_only = true,
                "samesite" => {
                    same_site = matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "strict" | "lax" | "none"
                    )
                }
                _ => (),
            }
        }
        if !(secure && http_only && same_site) {
            first.get_or_insert(index);
            affected += 1;
            missing[0] |= !secure;
            missing[1] |= !http_only;
            missing[2] |= !same_site;
        }
    }
    let labels: Vec<_> = missing
        .into_iter()
        .zip(["Secure", "HttpOnly", "SameSite"])
        .filter_map(|(absent, label)| absent.then_some(label))
        .collect();
    Ok(first.map(|index| {
        x.evidence(
            Part::ResponseHeader {
                name: "Set-Cookie".into(),
                index,
            },
            &format!(
                "Across {affected} cookie field(s), missing or invalid attributes include {}.",
                labels.join(", ")
            ),
        )
    }))
}

fn cors(x: &Exchange<'_>) -> Result<Option<Evidence>, Incomplete> {
    let name = "Access-Control-Allow-Origin";
    if x.response_headers().get("access-control-allow-credentials") == Some("true")
        && matches!(x.response_headers().get(name), Some("*" | "null"))
    {
        return Ok(header_issue(
            x,
            name,
            "The response pairs credential support with a wildcard or null origin. Review the intended policy.",
        ));
    }
    Ok(None)
}

fn cache(x: &Exchange<'_>) -> Result<Option<Evidence>, Incomplete> {
    let name = "Cache-Control";
    if !has_entity(x)
        || (x.request.headers.get("authorization").is_none()
            && x.response_headers().get("set-cookie").is_none())
    {
        return Ok(None);
    }
    let mut public = false;
    for token in x
        .response_headers()
        .get_all(name)
        .flat_map(|s| s.split(','))
    {
        match token.trim().to_ascii_lowercase().as_str() {
            "public" => public = true,
            "no-store" | "private" => return Ok(None),
            _ => (),
        }
    }
    Ok(if public {
        header_issue(
            x,
            name,
            "A public caching directive accompanies an authenticated request or a cookie-setting response.",
        )
    } else {
        None
    })
}

fn content_type(x: &Exchange<'_>) -> Result<Option<Evidence>, Incomplete> {
    let name = "Content-Type";
    if !has_entity(x) {
        return Ok(None);
    }
    if x.response_headers().get_all(name).count() == 1
        && x.mime().is_some_and(super::valid_media_type)
    {
        return Ok(None);
    }
    Ok(header_issue(
        x,
        name,
        "A non-empty representation lacks one unambiguous media type.",
    ))
}

fn url_privacy(x: &Exchange<'_>) -> Result<Option<Evidence>, Incomplete> {
    if !x.url.username().is_empty()
        || x.url.password().is_some()
        || x.url.query_pairs().any(|(key, value)| {
            !value.is_empty()
                && matches!(
                    key.to_ascii_lowercase().as_str(),
                    "password" | "passwd" | "access_token" | "api_key" | "apikey" | "client_secret"
                )
        })
    {
        return Ok(Some(x.evidence(
            Part::RequestUrl,
            "The URL contains user credentials or a nonempty sensitive parameter. Values omitted.",
        )));
    }
    Ok(None)
}

fn body<'a>(x: &'a Exchange<'_>) -> Result<&'a [u8], Incomplete> {
    x.body.ok_or(Incomplete::EncodedBody)
}

fn mark(x: &Exchange<'_>, range: std::ops::Range<usize>, text: &str) -> Option<Evidence> {
    let mut e = x.evidence(Part::ResponseBody, text);
    e.range = Some(range);
    Some(e)
}

fn email(x: &Exchange<'_>) -> Result<Option<Evidence>, Incomplete> {
    static EMAIL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i-u)\b[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,63}\b").unwrap());
    Ok(EMAIL.find(body(x)?).and_then(|m| {
        mark(
            x,
            m.range(),
            "An email-shaped value was observed. Value omitted.",
        )
    }))
}

fn card(x: &Exchange<'_>) -> Result<Option<Evidence>, Incomplete> {
    static NUMBER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?-u)\b[0-9](?:[ -]?[0-9]){12,18}\b").unwrap());
    let bytes = body(x)?;
    for (i, m) in NUMBER.find_iter(bytes).enumerate() {
        if i >= 256 {
            return Err(Incomplete::Budget);
        }
        let digits = m
            .as_bytes()
            .iter()
            .copied()
            .filter(u8::is_ascii_digit)
            .map(|d| d - b'0');
        let mut sum = 0u16;
        let mut distinct = false;
        for (i, n) in digits.rev().enumerate() {
            distinct |= n != bytes[m.start()] - b'0';
            let n = if i % 2 == 1 { n * 2 } else { n };
            sum += u16::from(if n > 9 { n - 9 } else { n });
        }
        if distinct && sum.is_multiple_of(10) {
            return Ok(mark(
                x,
                m.range(),
                "A 13–19 digit number passes the Luhn checksum. Value omitted.",
            ));
        }
    }
    Ok(None)
}

mod forms;
use forms::{mixed, password_autocomplete, password_transport};
