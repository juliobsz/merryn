use std::{collections::BTreeMap, time::Duration};

use super::*;
use crate::net::OutboundResponse;

fn response(body: &[u8]) -> OutboundResponse {
    let head = b"HTTP/1.1 302 Found\r\nContent-Type: Application/JSON; charset=utf-8\r\nLocation: /first\r\nLocation: /second\r\n\r\n";
    OutboundResponse {
        raw: [&head[..], body].concat(),
        elapsed: Duration::from_micros(1500),
        exchange_id: Some(5),
    }
}

fn config() -> AnalysisConfig {
    AnalysisConfig {
        extractors: BTreeMap::from([
            (
                "name".into(),
                Extractor::Regex {
                    pattern: r#""name": "([^"]+)""#.into(),
                    group: 1,
                },
            ),
            (
                "title".into(),
                Extractor::Between {
                    start: "[".into(),
                    end: "]".into(),
                },
            ),
            ("location".into(), Extractor::Header("LOCATION".into())),
            ("number".into(), Extractor::JsonPointer("/a~1b/~0/0".into())),
            (
                "nothing".into(),
                Extractor::JsonPointer("/a~1b/~0/1".into()),
            ),
            ("absent".into(), Extractor::JsonPointer("/other".into())),
        ]),
        grep: BTreeMap::from([
            ("alpha".into(), "(?i)alpha".into()),
            ("beta".into(), "beta".into()),
        ]),
    }
}

#[test]
fn response_columns_and_json_pointer_escapes() {
    let saved = serde_json::to_string(&config()).unwrap();
    let analyzer = serde_json::from_str::<AnalysisConfig>(&saved)
        .unwrap()
        .compile()
        .unwrap();
    let body = b"{\n\"name\": \"Alpha\",\n\"a/b\": {\"~\": [1,null]}\n}\n";
    let row = analyzer
        .analyze(&response(body), Some("Alpha"), None)
        .unwrap();
    assert_eq!(row.status, 302);
    assert_eq!(row.exchange_id, Some(5));
    assert_eq!(row.content_type.as_deref(), Some("application/json"));
    assert_eq!(row.location.as_deref(), Some("/first"));
    assert_eq!(row.length, body.len());
    assert_eq!(row.words, 7);
    assert_eq!(row.lines, 4);
    assert_eq!(row.elapsed, Duration::from_micros(1500));
    assert_eq!(row.extracted["name"].as_deref(), Some("Alpha"));
    assert_eq!(row.extracted["title"].as_deref(), Some("1,null"));
    assert_eq!(row.extracted["number"].as_deref(), Some("1"));
    assert_eq!(row.extracted["nothing"].as_deref(), Some("null"));
    assert_eq!(row.extracted["location"], row.location);
    assert_eq!(row.extracted["absent"], None);
    assert!(row.grep["alpha"]);
    assert!(!row.grep["beta"]);
    assert!(row.reflected);
    assert_eq!(row.anomaly, None);
}

#[test]
fn non_utf8_and_missing_matches_preserve_byte_count() {
    let analyzer = config().compile().unwrap();
    let row = analyzer
        .analyze(&response(b"\xff\n[]\r\n"), Some(""), None)
        .unwrap();
    assert_eq!((row.length, row.lines, row.words), (6, 2, 2));
    assert_eq!(row.extracted["title"].as_deref(), Some(""));
    assert_eq!(row.extracted["name"], None);
    assert_eq!(row.extracted["number"], None);
    assert!(!row.reflected);
    let mut broken = response(b"");
    broken.raw.clear();
    assert!(analyzer.analyze(&broken, None, None).is_err());
}

#[test]
fn invalid_column_identifies_its_name_at_compile_time() {
    for spec in [
        Extractor::Regex {
            pattern: "(".into(),
            group: 0,
        },
        Extractor::Regex {
            pattern: "(one)".into(),
            group: 2,
        },
        Extractor::JsonPointer("/a~2".into()),
        Extractor::JsonPointer("x".into()),
        Extractor::Between {
            start: "".into(),
            end: "]".into(),
        },
        Extractor::Header("bad name".into()),
    ] {
        let config = AnalysisConfig {
            extractors: BTreeMap::from([("invalid".into(), spec)]),
            ..Default::default()
        };
        assert_eq!(config.compile().err().unwrap().name, "invalid");
    }
    let mut config = config();
    config.grep.insert("bad grep".into(), "(".into());
    assert_eq!(config.compile().err().unwrap().name, "bad grep");
}

#[test]
fn anomaly_score_is_bounded_and_ignores_timing() {
    let analyzer = config().compile().unwrap();
    let baseline = analyzer.analyze(&response(b""), None, None).unwrap();
    let mut next = response(b"");
    next.elapsed = Duration::from_secs(30);
    assert_eq!(
        analyzer
            .analyze(&next, None, Some(&baseline))
            .unwrap()
            .anomaly,
        Some(0)
    );
    let first = analyzer.analyze(&response(b"abc"), None, None).unwrap();
    assert_eq!(
        analyzer
            .analyze(&response(b"abcdef"), None, Some(&first))
            .unwrap()
            .anomaly,
        Some(15)
    );
    next.raw = b"HTTP/1.1 200 OK\n\nalpha".to_vec();
    let row = analyzer.analyze(&next, None, Some(&baseline)).unwrap();
    assert_eq!(row.anomaly, Some(100));
    assert_eq!(baseline.difference(&row), 100);
}

fn row(id: i64, body: &[u8]) -> ResultRow {
    let mut saved = response(body);
    saved.exchange_id = Some(id);
    config()
        .compile()
        .unwrap()
        .analyze(&saved, Some("alpha"), None)
        .unwrap()
}

#[test]
fn views_sort_stably_without_disturbing_fifo_eviction() {
    let mut store = ResultStore::new(3);
    store.push(row(1, b"aa"));
    store.push(row(2, b"b"));
    store.push(row(3, b"c"));
    let order = Sort {
        column: Column::Length,
        descending: false,
    };
    let filter = ResultFilter::default();
    let ids = |view: ResultView<'_>| {
        view.rows
            .iter()
            .map(|r| r.exchange_id.unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(store.view(&filter, Some(&order))), [2, 3, 1]);
    assert_eq!(store.push(row(4, b"dddd")).unwrap().exchange_id, Some(1));
    assert_eq!(ids(store.view(&filter, None)), [2, 3, 4]);
    let mut disabled = ResultStore::new(0);
    assert!(disabled.push(row(0, b"")).is_some());
    assert!(disabled.view(&filter, None).rows.is_empty());
}

#[test]
fn filters_and_export_use_the_same_sorted_selection() {
    let mut store = ResultStore::new(4);
    for (id, body) in [
        (1, "alpha [a]"),
        (2, "alpha [z]"),
        (3, "beta [b]"),
        (4, "alpha"),
    ] {
        store.push(row(id, body.as_bytes()));
    }
    let mut filter = ResultFilter {
        status: Some(302),
        min_length: Some(6),
        max_length: Some(10),
        reflected: Some(true),
        grep: Some(("beta".into(), false)),
        contains: Some("/first".into()),
        ..Default::default()
    };
    let sort = Sort {
        column: Column::Extracted("title".into()),
        descending: true,
    };
    let selection = store.view(&filter, Some(&sort));
    let mut json = vec![];
    selection.write_json(&mut json).unwrap();
    let rows: Vec<ResultRow> = serde_json::from_slice(&json).unwrap();
    assert_eq!(rows, [row(2, b"alpha [z]"), row(1, b"alpha [a]")]);
    let mut csv = vec![];
    selection.write_csv(&mut csv).unwrap();
    let text = String::from_utf8(csv).unwrap();
    assert_eq!(text.lines().count(), 3);
    assert!(
        text.lines()
            .nth(1)
            .unwrap()
            .starts_with("2,302,9,2,1,1500,")
    );
    filter.min_anomaly = Some(0);
    assert!(store.view(&filter, None).rows.is_empty());
}

#[test]
fn csv_escapes_untrusted_text_and_unions_columns() {
    let mut first = row(1, b"");
    first.location = Some("=1+1".into());
    first.extracted = BTreeMap::from([("a,b".into(), Some("@a,\"b\"\r\nc".into()))]);
    let mut second = row(2, b"");
    second.extracted.clear();
    second.grep.clear();
    let mut store = ResultStore::new(2);
    store.push(first);
    store.push(second);
    let mut csv = vec![];
    store
        .view(&ResultFilter::default(), None)
        .write_csv(&mut csv)
        .unwrap();
    let text = String::from_utf8(csv).unwrap();
    assert!(text.contains("\"extract.a,b\",\"grep.alpha\",\"grep.beta\""));
    assert!(text.contains("\"'=1+1\""));
    assert!(text.contains("\"'@a,\"\"b\"\"\r\nc\""));
    assert!(text.ends_with(",\"\",,\r\n"));
}
