use super::*;
use serde_json::{Value, json};

fn request() -> ParsedRequest {
    ParsedRequest::parse(b"GET / HTTP/1.1\r\nHost: example.test\r\n\r\n").unwrap()
}
fn response(headers: &str, body: &str) -> ParsedResponse {
    ParsedResponse::parse(format!("HTTP/1.1 200 OK\r\n{headers}\r\n\r\n{body}").as_bytes()).unwrap()
}
fn url() -> Url {
    Url::parse("https://example.test/").unwrap()
}

fn evaluate(id: &str, headers: &str, body: &str, url: &str) -> Vec<Finding> {
    let req = request();
    let res = response(headers, body);
    let url = Url::parse(url).unwrap();
    let x = Exchange::new(1, 2, &url, &req, &res).unwrap();
    PassiveScanner::default().checks[id].evaluate(&x).unwrap()
}

const HTML: &str = "Content-Type: text/html; charset=UTF-8";
const HTTPS: &str = "https://example.test/";

#[test]
fn positive_and_clean_policy_fixtures_cover_registry() {
    let fixtures = [
        (
            "header.csp",
            "Content-Security-Policy: script-src *",
            "Content-Security-Policy: default-src 'self'",
            "text",
            "text",
        ),
        (
            "header.hsts",
            "Strict-Transport-Security: max-age=0",
            "Strict-Transport-Security: max-age=31536000; includeSubDomains",
            "text",
            "text",
        ),
        (
            "header.nosniff",
            "X-Content-Type-Options: invalid",
            "X-Content-Type-Options: nosniff",
            "text",
            "text",
        ),
        (
            "header.frames",
            "X-Frame-Options: allow",
            "Content-Security-Policy: frame-ancestors 'none'",
            "text",
            "text",
        ),
        (
            "header.referrer",
            "Referrer-Policy: unsafe-url",
            "Referrer-Policy: no-referrer",
            "text",
            "text",
        ),
        (
            "cookie.flags",
            "Set-Cookie: a=b; Secure; HttpOnly; SameSite=Lax\r\nSet-Cookie: id=private",
            "Set-Cookie: id=private; secure; HTTPONLY; SameSite=Strict",
            "text",
            "text",
        ),
        (
            "cors.credentials",
            "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Credentials: true",
            "Access-Control-Allow-Origin: https://example.test\r\nAccess-Control-Allow-Credentials: true",
            "text",
            "text",
        ),
        (
            "cache.private",
            "Set-Cookie: id=private\r\nCache-Control: public, max-age=600",
            "Set-Cookie: id=private\r\nCache-Control: no-store",
            "text",
            "text",
        ),
        (
            "privacy.email",
            "",
            "",
            "a.person@example.test",
            "a.person at example",
        ),
        (
            "privacy.card",
            "",
            "",
            "4111 1111 1111 1111",
            "4111 1111 1111 1112",
        ),
        (
            "html.password-transport",
            "",
            "",
            "<form action='http://example.test/'><input TYPE=password>",
            "<form action='https://example.test/'><input type='password'>",
        ),
        (
            "html.password-autocomplete",
            "",
            "",
            "<input name=p type=password>",
            "<input autocomplete='current-password' type=password>",
        ),
        (
            "html.mixed-content",
            "",
            "",
            "<IMG src='http://example.test/photo'>",
            "<!-- <img src='http://example.test/photo'> --><img src='/photo'>",
        ),
    ];
    let mut covered = BTreeSet::new();
    for (id, bad, good, bad_body, good_body) in fixtures {
        let header = |s: &str| format!("{HTML}\r\n{s}");
        let findings = evaluate(id, &header(bad), bad_body, HTTPS);
        assert_eq!(findings.len(), 1, "{id}");
        assert_eq!(findings[0].rule_id, id);
        assert_eq!(findings[0].evidence[0].exchange_id, 1);
        assert!(!findings[0].evidence[0].snippet.contains("id=private"));
        assert!(
            evaluate(id, &header(good), good_body, HTTPS).is_empty(),
            "{id}"
        );
        covered.insert(id);
    }
    assert_eq!(
        evaluate("content.type", "X-Test: ok", "text", HTTPS).len(),
        1
    );
    assert!(evaluate("content.type", HTML, "text", HTTPS).is_empty());
    covered.insert("content.type");
    let f = evaluate(
        "privacy.url",
        HTML,
        "text",
        "https://user:dummy@example.test/?password=private#hidden",
    );
    assert_eq!(f[0].url, HTTPS);
    let saved = serde_json::to_string(&f).unwrap();
    assert!(!saved.contains("dummy") && !saved.contains("private") && !saved.contains("hidden"));
    assert!(evaluate("privacy.url", HTML, "text", HTTPS).is_empty());
    covered.insert("privacy.url");
    assert_eq!(covered, PassiveScanner::default().ids().collect());
}

#[test]
fn missing_policies_are_contextual() {
    for id in [
        "header.csp",
        "header.frames",
        "header.referrer",
        "header.hsts",
        "header.nosniff",
    ] {
        assert!(matches!(
            evaluate(id, HTML, "text", HTTPS)[0].evidence[0].part,
            Part::MissingHeader(_)
        ));
    }
    assert!(evaluate("header.hsts", HTML, "text", "http://example.test").is_empty());
    assert!(evaluate("header.csp", "Content-Type: application/json", "{}", HTTPS).is_empty());
    assert!(
        evaluate(
            "header.frames",
            &format!("{HTML}\r\nX-Frame-Options: SAMEORIGIN"),
            "text",
            HTTPS
        )
        .is_empty()
    );
    assert!(evaluate("header.csp",&format!("{HTML}\r\nContent-Security-Policy: default-src 'none'; script-src 'nonce-abc' 'unsafe-inline'"),"text",HTTPS).is_empty());
    assert_eq!(
        evaluate(
            "html.password-transport",
            HTML,
            "<input type=password>",
            "http://example.test/"
        )
        .len(),
        1
    );
}

fn rule(condition: Value) -> String {
    json!({"id":"test","version":"1","severity":"medium","condition":condition,
    "finding":{"title":"policy","description":"review","remediation":"change","cwe":16}})
    .to_string()
}

#[test]
fn custom_boolean_tree_handles_duplicate_headers_and_side() {
    let document = rule(json!({"op":"all","conditions":[
        {"op":"header-present","side":"request","name":"Host"},
        {"op":"header-absent","name":"Host"},
        {"op":"header-matches","name":"X-Policy","pattern":"^second$"},
        {"op":"mime","value":"Text/HTML"},
        {"op":"url-regex","pattern":"example[.]test/$"},
        {"op":"not","condition":{"op":"status","value":204}},
        {"op":"any","conditions":[{"op":"status","value":301},{"op":"body-regex","pattern":"test"}]}
    ]}));
    let check = CustomCheck::from_json(&document).unwrap();
    let req = request();
    let url = url();
    for (body, count) in [("test", 1), ("clean", 0)] {
        let res = response(
            &format!("{HTML}\r\nX-Policy: first\r\nx-policy: second"),
            body,
        );
        let x = Exchange::new(1, 2, &url, &req, &res).unwrap();
        let findings = check.evaluate(&x).unwrap();
        assert_eq!(findings.len(), count);
        if count > 0 {
            assert_eq!(findings[0].cwe, Some(16));
        }
    }
    let mut scanner = PassiveScanner::empty();
    scanner.register(check).unwrap();
    assert!(
        scanner
            .register(CustomCheck::from_json(&document).unwrap())
            .is_err()
    );
}

#[test]
fn useful_validation_errors() {
    for (c, msg) in [
        (json!({"op":"status","value":99}), "value"),
        (json!({"op":"any","conditions":[]}), "empty"),
        (json!({"op":"mime","value":"html"}), "media type"),
        (json!({"op":"header-absent","name":"bad name"}), "name"),
        (
            json!({"op":"body-regex","pattern":"["}),
            "condition.pattern",
        ),
        (json!({"op":"status","value":200,"typo":4}), "typo"),
    ] {
        let e = CustomCheck::from_json(&rule(c)).unwrap_err();
        assert!(e.to_string().contains(msg), "{e}");
    }
    let mut nested = json!({"op":"status","value":200});
    for _ in 0..10 {
        nested = json!({"op":"not","condition":nested});
    }
    assert!(
        CustomCheck::from_json(&rule(nested))
            .unwrap_err()
            .0
            .contains("levels")
    );
    assert!(CustomCheck::from_json(&" ".repeat(33000)).is_err());
}

#[test]
fn budget_and_partial_bodies_are_never_negated() {
    let req = request();
    let url = url();
    let document = rule(json!({"op":"not","condition":{"op":"body-regex","pattern":"absent"}}));
    let check = CustomCheck::from_json(&document).unwrap().with_budget(3);
    for (res, error) in [
        (response(HTML, "test"), Incomplete::Budget),
        (
            response(HTML, &"a".repeat(MAX_BODY + 1)),
            Incomplete::TruncatedBody,
        ),
        (
            response("Content-Encoding: gzip", "test"),
            Incomplete::EncodedBody,
        ),
    ] {
        let x = Exchange::new(1, 2, &url, &req, &res).unwrap();
        assert_eq!(check.evaluate(&x), Err(error));
    }
}

#[test]
fn disabled_checks_progress_dedup_and_cancel() {
    let req = request();
    let url = url();
    let res = response(HTML, "text");
    let exchanges: Vec<_> = (1..=3)
        .map(|id| Exchange::new(id, id, &url, &req, &res).unwrap())
        .collect();
    let mut scanner = PassiveScanner::default();
    assert!(scanner.set_enabled("header.csp", false));
    assert!(!scanner.set_enabled("unknown", false));
    let control = ScanControl::default();
    let cancel = control.clone();
    let mut store = FindingStore::default();
    let mut seen = vec![];
    let p = scanner.scan_batch(&exchanges, &mut store, &control, |p| {
        seen.push(p.completed);
        if p.completed == 2 {
            cancel.cancel();
        }
    });
    assert!(p.cancelled);
    assert_eq!(seen, [1, 2, 2]);
    assert_eq!(p.observations, p.inserted * 2);
    assert_eq!(p.checks_run, (scanner.ids().count() - 1) * 2);
    assert!(
        store
            .list(&Default::default(), Default::default())
            .iter()
            .all(|f| f.rule_id != "header.csp" && f.evidence.len() == 2)
    );
    scanner.set_enabled("header.csp", true);
    assert_eq!(scanner.scan(&exchanges[0], &mut store).inserted, 1);
}

#[test]
fn input_limits_and_body_offsets() {
    let req = request();
    let url = url();
    let mut res = response(HTML, "é a@example.test");
    let x = Exchange::new(1, 2, &url, &req, &res).unwrap();
    let f = PassiveScanner::default().checks["privacy.email"]
        .evaluate(&x)
        .unwrap();
    let range = f[0].evidence[0].range.clone().unwrap();
    assert_eq!(&res.body[range], b"a@example.test");
    assert!(
        !serde_json::to_string(&f)
            .unwrap()
            .contains("a@example.test")
    );
    res.headers.append("X-Large", "a".repeat(MAX_HEAD_BYTES));
    assert!(matches!(
        Exchange::new(1, 2, &url, &req, &res),
        Err(InputError::HeadersTooLarge)
    ));
}

#[test]
fn partial_capture_is_visible_even_below_the_scanner_limit() {
    let req = request();
    let url = url();
    let res = response(HTML, "test");
    let x = Exchange::new(1, 2, &url, &req, &res)
        .unwrap()
        .with_partial_body();
    let mut scanner = PassiveScanner::empty();
    scanner
        .register(
            CustomCheck::from_json(&rule(json!({"op":"body-regex","pattern":"test$"}))).unwrap(),
        )
        .unwrap();
    let p = scanner.scan(&x, &mut FindingStore::default());
    assert_eq!(
        (p.incomplete_checks, p.truncated_bodies, p.observations),
        (1, 1, 0)
    );
}

#[test]
fn repeated_cookies_retain_flag_summary_and_omit_values() {
    let rows = evaluate(
        "cookie.flags",
        "Set-Cookie: id=private; SameSite=Lax; Secure\r\nSet-Cookie: lang=hidden; HttpOnly",
        "",
        HTTPS,
    );
    let summary = &rows[0].description;
    for label in ["Secure", "HttpOnly", "SameSite"] {
        assert!(summary.contains(label));
    }
    assert!(!summary.contains("private") && !summary.contains("hidden"));
}
