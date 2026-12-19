use super::*;

fn sample() -> Finding {
    let mut f = Finding::new(
        "headers",
        "1",
        "Title",
        Severity::Medium,
        "EXAMPLE.test",
        "https://example.test/",
        10,
    );
    f.evidence.push(Evidence {
        exchange_id: 1,
        part: Part::ResponseHeader {
            name: "Set-Cookie".into(),
            index: 0,
        },
        range: Some(0..10),
        snippet: "session=private\r\n    folded-secret".into(),
    });
    f
}

#[test]
fn round_trip_merge_preserves_triage_and_unique_evidence() {
    let mut store = FindingStore::default();
    let mut f = sample();
    let id = store.add(f.clone());
    store
        .update(id, Status::FalsePositive, "triaged".into(), 15)
        .unwrap();
    let mut store: FindingStore =
        serde_json::from_str(&serde_json::to_string(&store).unwrap()).unwrap();
    assert_eq!(store.add(f.clone()), id);
    f.evidence[0].exchange_id = 2;
    f.severity = Severity::High;
    f.updated_at = 17;
    assert_eq!(store.add(f), id);
    let row = store.get(id).unwrap();
    assert_eq!(row.evidence.len(), 2);
    assert_eq!(row.notes, "triaged");
    assert_eq!(row.status, Status::FalsePositive);
    assert_eq!(row.updated_at, 17);
    assert_eq!(row.severity, Severity::High);
    assert_eq!(store.len(), 1);
}

#[test]
fn version_subject_limit_filter_and_sort() {
    let mut store = FindingStore::default();
    let mut f = sample();
    for id in 1..=100 {
        f.evidence[0].exchange_id = id;
        store.add(f.clone());
    }
    assert_eq!(store.get(1).unwrap().evidence.len(), MAX_EVIDENCE);
    f.rule_version = "2".into();
    f.severity = Severity::Critical;
    let second = store.add(f.clone());
    f.subject = "distinct".into();
    store.add(f);
    assert_eq!(store.len(), 3);
    let filter = FindingFilter {
        host: Some("example.TEST".into()),
        exchange_id: Some(100),
        ..Default::default()
    };
    assert_eq!(store.list(&filter, FindingSort::Id).len(), 2);
    assert_eq!(
        store.list(&Default::default(), FindingSort::SeverityDescending)[0].id,
        second
    );
}

#[test]
fn rejects_inconsistent_saved_ids() {
    let mut store = FindingStore::default();
    store.add(sample());
    let mut data = serde_json::to_value(store).unwrap();
    data["records"]["1"]["id"] = 2.into();
    assert!(serde_json::from_value::<FindingStore>(data).is_err());
}

#[test]
fn markup_is_inert_and_redaction_precedes_rendering() {
    let mut f = sample();
    f.title = "</h2><script>alert('x')</script> & \"".into();
    f.notes = "\0\u{ffff}\r<img src=x>\n\n[click](https://example.test)".into();
    f.evidence.push(Evidence {
        exchange_id: 2,
        part: Part::ResponseBody,
        range: None,
        snippet: "</pre><svg/onload=bad>".into(),
    });
    f.evidence.push(Evidence {
        exchange_id: 2,
        part: Part::RequestHeader {
            name: "X_API.Key".into(),
            index: 2,
        },
        range: None,
        snippet: "anothersecret".into(),
    });
    use ReportFormat::*;
    for format in [Html, Markdown, Xml, Json] {
        let out = render_report(
            [&f],
            ReportOptions {
                format,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!out.contains("private") && !out.contains("anothersecret"));
        assert!(out.contains("[redacted]"));
        assert!(!out.contains("folded-secret"));
        match format {
            Html | Xml => {
                for bad in ["<script", "<svg", "<img", "\0", "\u{ffff}"] {
                    assert!(!out.contains(bad));
                }
                assert!(out.contains("&lt;/pre&gt;") && out.contains("&amp;"));
            }
            Markdown => {
                assert!(out.contains("\n    <img") && out.contains("\n    [click]"));
            }
            Json => {
                let v: serde_json::Value = serde_json::from_str(&out).unwrap();
                assert_eq!(v["summary"]["medium"], 1);
                assert_eq!(v["findings"][0]["title"], f.title);
            }
        }
        let clear = render_report(
            [&f],
            ReportOptions {
                format,
                redact_sensitive_headers: false,
            },
        )
        .unwrap();
        assert!(clear.contains("private"));
    }
}
