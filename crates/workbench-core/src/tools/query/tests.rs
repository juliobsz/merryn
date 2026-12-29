use super::*;
use crate::{
    Annotation, AnnotationColor, BodyCaptureLayer, FinishExchange, FinishMessage, HeaderFidelity,
    HeaderField, ListOrder, NewBody, NewRequest, NewResponse, Project, ProjectReader, ScopeKind,
    ScopeRules, WorkbenchCore, browse::BODY_WINDOW_LEN, fixture,
};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

#[test]
fn syntax_errors_are_utf8_byte_ranges() {
    for (input, span) in [
        ("", 0..0),
        ("a and", 5..5),
        ("'é' or (", 9..9),
        ("(a", 2..2),
        ("req.host =", 10..10),
        ("req.host what x", 9..13),
        ("req.nope eq 2", 0..8),
        ("req.header[''] eq x", 11..13),
        ("resp.status > 2xx", 14..17),
        ("note ~ '['", 7..10),
        ("note = 'é", 7..10),
        (r#""a\z""#, 2..4),
        ("'abc\\", 4..5),
        ("a or )", 5..6),
        ("preset:''", 7..9),
    ] {
        assert_eq!(parse(input).unwrap_err().span, span, "{input}");
    }
}

#[test]
fn precedence_escapes_and_aliases_round_trip() {
    let input = r#"req.header["X-A"] contains "a\n\"b\\" OR not (resp.status>=404 and 'a b') and req.path ~ '\\d+'"#;
    let ast = parse(input).unwrap();
    let Expr::Or(xs) = &ast else { panic!() };
    assert!(matches!(xs[1], Expr::And(_)));
    assert_eq!(parse(&ast.to_string()).unwrap(), ast);
    for input in [
        "(a or b) or c",
        "(a and b) and c",
        "note != '\\t'",
        "preset:\"x y\"",
        "resp.header['Date'] eq x",
        "req.port<=80 and row.id>1",
        "not not 'or'",
        "req.host = '[::1]'",
    ] {
        assert_eq!(
            parse(&normalize(input).unwrap()).unwrap(),
            parse(input).unwrap()
        );
    }
}

#[test]
fn expansion_is_bounded_and_errors_refer_to_outer_name() {
    let q = Query::with_presets("preset:a and x", |s| match s {
        "a" => Some("preset:b or y".into()),
        "b" => Some("req.method=GET".into()),
        _ => None,
    })
    .unwrap();
    assert_eq!(
        q.expression(),
        &parse("(req.method=GET or y) and x").unwrap()
    );
    let err = Query::with_presets("preset:'a'", |_| Some("preset:a".into())).unwrap_err();
    assert_eq!(err.span, 7..10);
    assert!(err.message.contains("cyclic"));
    assert!(Query::compile("preset:missing").is_err());
    assert!(parse(&format!("{}x", "not ".repeat(1000))).is_err());
    assert!(parse(&vec!["x"; 129].join(" or ")).is_err());
}

#[test]
fn legacy_translation_preserves_host_and_impossible_filters() {
    assert_eq!(
        translate_history("Host=[ABCD::1] AND method=GET and status=200").unwrap(),
        r#"req.method eq "GET" and req.host eq "[abcd::1]" and resp.status eq 200"#
    );
    assert_eq!(
        translate_history("method=GET and method=POST").unwrap(),
        "row.id lt 0"
    );
    assert!(translate_history("status=9999").is_err());
    assert!(normalize("   ").is_err());
}

#[test]
fn planner_retains_only_safe_conditions_and_live_bindings() {
    let plan = |s| Query::compile(s).unwrap().plan(false);
    let p = plan("req.method=GET and not (row.id=2 and hello) and resp.status>400");
    assert_eq!(p.params.len(), 2);
    assert!(!p.where_sql.contains("e.id"));
    assert_eq!(
        p.residual(),
        Some(&parse("not (row.id=2 and hello)").unwrap())
    );
    let p = plan("(req.method=GET and hello) or (req.method=POST and world)");
    assert!(p.where_sql.contains(" OR "));
    assert_eq!(p.params.len(), 2);
    assert!(matches!(p.residual(), Some(Expr::Or(_))));
    let p = plan("req.method=GET or hello");
    assert_eq!(p.where_sql, "1");
    assert!(p.params.is_empty());
    let p = plan("not (row.id=2 or resp.status<300)");
    assert!(p.residual().is_none());
    assert!(p.where_sql.contains("IS NOT TRUE"));
    assert!(!plan("source=proxy").where_sql.contains("source"));
    assert!(
        Query::compile("source=proxy")
            .unwrap()
            .plan(true)
            .where_sql
            .contains("e.source")
    );
}

struct Dir(PathBuf);
impl Dir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "wb-query-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> PathBuf {
        self.0.join("test.wbproj")
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn request() -> NewRequest {
    NewRequest {
        connection_id: None,
        stream_id: None,
        method: "POST".into(),
        authority: "Example.TEST:8443".into(),
        path: "/api/test.json?q=a+b%21".into(),
        protocol_version: "HTTP/1.1".into(),
        fidelity: HeaderFidelity::ParsedFields,
        headers: vec![
            HeaderField::text("Cookie", "foo=b; sid=f=="),
            HeaderField::text("X-Tag", "a"),
            HeaderField::text("x-tag", "b"),
        ],
        started_at_ms: 1,
        body: None,
    }
}

const JSON: &[u8] = br#"{"user":{"name":"A B"}}"#;

fn setup(dir: &Dir, response: &[u8]) -> (WorkbenchCore, ProjectReader) {
    setup_with(dir, response, None)
}

fn setup_with(
    dir: &Dir,
    response: &[u8],
    encoding: Option<&str>,
) -> (WorkbenchCore, ProjectReader) {
    let mut core = WorkbenchCore::new();
    let info = core.create_project(dir.path()).unwrap();
    core.add_scope_rule(&info.id, ScopeKind::In, "example.test/api/")
        .unwrap();
    let body = || {
        Some(NewBody {
            capture_layer: BodyCaptureLayer::SyntheticUnframed,
            expected_len: None,
            chunk_limit: None,
        })
    };
    let row = core
        .begin_exchange(&NewRequest {
            body: body(),
            ..request()
        })
        .unwrap();
    core.append_body_bytes(row.request_body_id.unwrap(), b"hello world")
        .unwrap();
    core.finish_message(row.request_revision_id, &FinishMessage::complete())
        .unwrap();
    let resp = core
        .begin_response(
            row.exchange_id,
            &NewResponse {
                status_code: 201,
                reason_phrase: Some("Created".into()),
                protocol_version: "HTTP/1.1".into(),
                headers: [
                    HeaderField::text("Content-Type", "Application/JSON; charset=utf-8"),
                    HeaderField::text("Set-Cookie", "foo=c; Path=/"),
                ]
                .into_iter()
                .chain(encoding.map(|e| HeaderField::text("Content-Encoding", e)))
                .collect(),
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: 2,
                body: body(),
            },
        )
        .unwrap();
    for chunk in response.chunks(BODY_WINDOW_LEN) {
        core.append_body_bytes(resp.body_id.unwrap(), chunk)
            .unwrap();
    }
    core.finish_message(resp.revision_id, &FinishMessage::complete())
        .unwrap();
    core.finish_exchange(
        row.exchange_id,
        &FinishExchange::complete(Some(43), Some(42)),
    )
    .unwrap();
    core.save_annotation(
        &info.id,
        row.exchange_id,
        Annotation {
            color: Some(AnnotationColor::Blue),
            note: "Check this".into(),
        },
    )
    .unwrap();
    core.begin_exchange(&NewRequest {
        authority: "[::1]:80".into(),
        method: "GET".into(),
        path: "/".into(),
        ..request()
    })
    .unwrap();
    let reader = core.open_reader().unwrap();
    (core, reader)
}

fn ids(reader: &ProjectReader, input: &str) -> Vec<i64> {
    Query::compile(input)
        .unwrap()
        .page(
            reader,
            None,
            100,
            DEFAULT_BODY_LIMIT,
            &AtomicBool::new(false),
        )
        .unwrap()
        .rows
        .iter()
        .map(|s| s.seq)
        .collect()
}

#[test]
fn real_metadata_and_lazy_fields_agree_with_evaluator() {
    let dir = Dir::new();
    let (_core, reader) = setup(&dir, JSON);
    let scopes = ScopeRules::new(reader.scope_rules().unwrap());
    let rows = reader
        .list_exchanges(ListOrder::Descending, None, None)
        .unwrap();
    for input in [
        "req.method eq POST and req.host eq EXAMPLE.test and req.port=8443",
        "req.path='/api/test.json' and req.query='q=a+b%21' and req.ext=json",
        "req.method=POST and req.header['X-TAG']=b and req.headers cont 'Cookie: foo' and req.header['missing'] ncont z",
        "not (req.header['x-tag'] ne a) and req.body like 'H_llo%'",
        "req.raw cont 'POST /api/' and req.len=11 and req.body nlike 'bye%'",
        "resp.status=201 and resp.len>10 and resp.time>=42 and resp.time lte 42",
        "resp.header['content-type'] contains JSON and resp.mime=application/json",
        "resp.raw ~ '^HTTP/1.1 201' and resp.body regex 'A B' and resp.body nregex xyz",
        "row.id=1 and scope=in and state=complete and color=blue and note cont this",
        "req.host cont EXAMPLE and req.path ncont xyz and resp.status cont 01",
        "WORLD",
        "created",
        "'check this'",
        "not (resp.status!=201 or resp.body ncont user)",
        "(req.method=GET and resp.body cont x) or (req.method=POST and hello)",
    ] {
        assert_eq!(ids(&reader, input), [1], "{input}");
        let query = Query::compile(input).unwrap();
        for row in &rows {
            let mut view = ReaderView::new(&reader, row, &scopes, None);
            assert_eq!(
                query
                    .matches(&mut view, DEFAULT_BODY_LIMIT, &AtomicBool::new(false))
                    .unwrap(),
                row.seq == 1,
                "{input}"
            );
        }
    }
}

#[test]
fn null_semantics_and_parameters_are_safe() {
    let dir = Dir::new();
    let (_core, reader) = setup(&dir, JSON);
    for input in [
        "not resp.status=201",
        "resp.status!=201",
        "not (note cont Check or resp.time>1)",
        "resp.len ne 23 and state=active",
        "req.host='[::1]'",
        "color ne blue",
        "resp.body ncont user",
        "not (resp.status>100 and hello)",
    ] {
        assert_eq!(ids(&reader, input), [2], "{input}");
    }
    assert!(ids(&reader, "req.method=\"GET' OR 1=1 --\"").is_empty());
    assert_eq!(ids(&reader, "not source=unknown"), [2, 1]);
    assert!(ids(&reader, "req.header['x-tag'] ne a").is_empty());
}

#[test]
fn sql_limits_details_and_cache_limits_body_bytes() {
    let dir = Dir::new();
    let (_core, reader) = setup(&dir, JSON);
    assert_eq!(ids(&reader, "req.method=POST and resp.len>0"), [1]);
    assert_eq!(reader.read_stats().detail_reads, 0);
    let q =
        Query::compile("req.method=POST and req.body cont hell and req.body ncont world").unwrap();
    let stop = AtomicBool::new(false);
    assert_eq!(q.page(&reader, None, 1, 5, &stop).unwrap().rows.len(), 1);
    let stats = reader.read_stats();
    assert_eq!(stats.detail_reads, 1);
    assert_eq!(stats.body_bytes, 5);
    stop.store(true, Ordering::Relaxed);
    assert!(matches!(
        q.page(&reader, None, 1, 10, &stop),
        Err(ReadError::Cancelled)
    ));
}

#[test]
fn keyset_residual_paging_matches_fixture_without_skips() {
    let dir = Dir::new();
    let mut p = Project::create(dir.path()).unwrap();
    fixture::store_history(
        &mut p,
        &fixture::StoreOptions {
            seed: fixture::DEFAULT_SEED,
            rows: 61,
            large_bodies: false,
            leave_last_active: true,
        },
    )
    .unwrap();
    let reader = p.open_reader().unwrap();
    let text = "(resp.status>=200 and req.header['X-Fixture-Row-Id'] ~ '[37]$') or (req.method=GET and resp.mime like 'text/%')";
    let query = Query::compile(text).unwrap();
    let scopes = ScopeRules::new(vec![]);
    let stop = AtomicBool::new(false);
    let expected: Vec<_> = reader
        .list_exchanges(ListOrder::Descending, None, None)
        .unwrap()
        .into_iter()
        .filter(|s| {
            query
                .matches(&mut ReaderView::new(&reader, s, &scopes, None), 0, &stop)
                .unwrap()
        })
        .collect();
    assert!(expected.len() > 3);
    let mut actual = vec![];
    let mut cursor = None;
    loop {
        let page = query.page(&reader, cursor, 3, 0, &stop).unwrap();
        actual.extend(page.rows);
        cursor = page.next_before;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(actual, expected);
    assert_eq!(reader.read_stats().body_bytes, 0);
}

#[test]
fn columns_serialize_extract_and_cache() {
    use Extract::*;
    use Side::*;
    let dir = Dir::new();
    let (_core, reader) = setup(&dir, JSON);
    let specs = [
        (
            Header {
                side: Request,
                name: "X-TAG".into(),
            },
            "a",
        ),
        (
            Cookie {
                side: Request,
                name: "sid".into(),
            },
            "f==",
        ),
        (
            Cookie {
                side: Response,
                name: "foo".into(),
            },
            "c",
        ),
        (QueryParam { name: "q".into() }, "a b!"),
        (Words { side: Request }, "2"),
        (Length { side: Request }, "11"),
        (Time, "42"),
        (
            Json {
                side: Response,
                pointer: "/user/name".into(),
            },
            "A B",
        ),
        (
            Regex {
                side: Response,
                pattern: "HTTP/1.1 ([0-9]+)".into(),
                group: 1,
            },
            "201",
        ),
    ];
    let defs: Vec<_> = specs
        .iter()
        .map(|(extract, name)| Column {
            name: name.to_string(),
            extract: extract.clone(),
        })
        .collect();
    let columns =
        Columns::compile(serde_json::from_str(&serde_json::to_string(&defs).unwrap()).unwrap())
            .unwrap();
    let rows = reader
        .list_exchanges(ListOrder::Ascending, None, None)
        .unwrap();
    let scopes = ScopeRules::new(vec![]);
    let mut view = ReaderView::new(&reader, &rows[0], &scopes, None);
    let stop = AtomicBool::new(false);
    let mut row = columns.row(&mut view, 100, &stop);
    for _ in 0..2 {
        for (i, (_, expected)) in specs.iter().enumerate() {
            assert_eq!(row.value(i).unwrap(), Some(*expected));
        }
    }
    assert_eq!(reader.read_stats().body_range_reads, 2);
    assert_eq!(reader.read_stats().detail_reads, 1);
}

#[test]
fn search_streams_across_windows_and_allows_capture_to_continue() {
    let dir = Dir::new();
    let mut body = vec![0xff; 4 * BODY_WINDOW_LEN];
    let needle = "Néedle".as_bytes();
    let starts = [
        BODY_WINDOW_LEN - 2,
        BODY_WINDOW_LEN + 9,
        body.len() - needle.len(),
    ];
    for &i in &starts {
        body[i..i + needle.len()].copy_from_slice(needle);
    }
    let (mut core, reader) = setup(&dir, &body);
    let opts = SearchOptions {
        side: Some(Side::Response),
        part: Some(Part::Body),
        ..Default::default()
    };
    let search = GlobalSearch::new("néedle", opts).unwrap();
    let mut hits = vec![];
    let mut appended = false;
    let mut previous = 0;
    let progress = search
        .run(&reader, &AtomicBool::new(false), |event| match event {
            SearchEvent::Hit(hit) => {
                assert_eq!(&hit.snippet[hit.highlight.clone()], "Néedle");
                assert_eq!(hit.side, Side::Response);
                assert_eq!(hit.part, Part::Body);
                hits.push(hit.offset as usize);
            }
            SearchEvent::Progress(p) => {
                assert!(p.body_bytes >= previous);
                previous = p.body_bytes;
                if !appended {
                    core.begin_exchange(&request()).unwrap();
                    appended = true;
                }
            }
        })
        .unwrap();
    assert_eq!(progress.hits, 3);
    assert_eq!(progress.scanned, 2);
    assert_eq!(progress.total, 2);
    assert_eq!(progress.body_bytes, body.len() as u64);
    assert_eq!(reader.exchange_count().unwrap(), 3);
    assert_eq!(hits, starts);
}

#[test]
fn search_case_regex_and_cancellation() {
    let dir = Dir::new();
    let (_core, reader) = setup(&dir, &vec![b'a'; BODY_WINDOW_LEN * 3]);
    let opts = SearchOptions {
        part: Some(Part::Headers),
        side: Some(Side::Request),
        regex: true,
        case_sensitive: true,
    };
    let stop = AtomicBool::new(false);
    for (pattern, count) in [("X-Tag: [ab]", 2), ("X-TAG", 0), ("^POST", 1)] {
        let p = GlobalSearch::new(pattern, opts)
            .unwrap()
            .run(&reader, &stop, |_| {})
            .unwrap();
        assert_eq!(p.hits, count);
    }
    assert_eq!(reader.read_stats().body_bytes, 0);
    assert!(GlobalSearch::new("[", opts).is_err());
    let result = GlobalSearch::new("missing", SearchOptions::default())
        .unwrap()
        .run(&reader, &stop, |e| {
            if let SearchEvent::Progress(p) = e
                && p.body_bytes >= BODY_WINDOW_LEN as u64
            {
                stop.store(true, Ordering::Relaxed);
            }
        });
    assert!(matches!(result, Err(ReadError::Cancelled)));
    assert!(reader.read_stats().body_bytes < 2 * BODY_WINDOW_LEN as u64);
}

#[test]
fn normalization_preserves_maximum_nesting() {
    let input = format!("{}a or b and c", "not ".repeat(32));
    let printed = normalize(&input).unwrap();
    assert_eq!(parse(&printed).unwrap(), parse(&input).unwrap());
}

#[test]
fn sqlite_can_seek_history_indexes_for_the_first_page() {
    let dir = Dir::new();
    let (_core, reader) = setup(&dir, JSON);
    let db = rusqlite::Connection::open_with_flags(
        &reader.info().path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    for (input, index) in [
        ("req.method=GET", "idx_exchanges_method_seq"),
        ("resp.status=201", "idx_exchanges_status_seq"),
        ("req.host=example.test", "idx_exchanges_host_seq"),
    ] {
        let plan = Query::compile(input).unwrap().plan(false);
        let sql = format!(
            "EXPLAIN QUERY PLAN SELECT e.id FROM exchanges e WHERE {} AND e.seq < ? ORDER BY e.seq DESC LIMIT ?",
            plan.where_sql
        );
        let mut args = plan.params;
        args.extend([
            rusqlite::types::Value::Integer(100),
            rusqlite::types::Value::Integer(10),
        ]);
        let detail: String = db
            .query_row(&sql, rusqlite::params_from_iter(args), |r| r.get(3))
            .unwrap();
        assert!(detail.contains(index), "{input} used {detail}");
    }
}

#[test]
fn regex_search_respects_body_anchors_and_finds_split_matches() {
    let dir = Dir::new();
    let mut body = vec![b'a'; 3 * BODY_WINDOW_LEN];
    let start = BODY_WINDOW_LEN - 2;
    body[start..start + 5].copy_from_slice(b"X123Y");
    body.push(b'Z');
    let (_core, reader) = setup(&dir, &body);
    let opts = SearchOptions {
        regex: true,
        case_sensitive: true,
        side: Some(Side::Response),
        part: Some(Part::Body),
    };
    for (pattern, expected) in [
        ("^a", vec![0]),
        ("X[0-9]+Y", vec![start]),
        ("a+$", vec![]),
        ("Z$", vec![body.len() - 1]),
    ] {
        let mut offsets = vec![];
        GlobalSearch::new(pattern, opts)
            .unwrap()
            .run(&reader, &AtomicBool::new(false), |e| {
                if let SearchEvent::Hit(hit) = e {
                    offsets.push(hit.offset as usize);
                }
            })
            .unwrap();
        assert_eq!(offsets, expected, "{pattern}");
    }
}

#[test]
fn column_configuration_rejects_bad_extractions() {
    for extract in [
        Extract::Regex {
            side: Side::Request,
            pattern: "x".into(),
            group: 1,
        },
        Extract::Json {
            side: Side::Response,
            pointer: "/bad~2".into(),
        },
        Extract::Header {
            side: Side::Request,
            name: "bad name".into(),
        },
    ] {
        assert!(
            Columns::compile(vec![Column {
                name: "test".into(),
                extract
            }])
            .is_err()
        );
    }
}

fn gzip(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::none());
    gz.write_all(data).unwrap();
    gz.finish().unwrap()
}

#[test]
fn body_limit_counts_decoded_bytes() {
    let dir = Dir::new();
    let text = [&[b'a'; 96][..], b"TAIL", b"BEYOND"].concat();
    let (_core, reader) = setup_with(&dir, &gzip(&text), Some("gzip"));
    let stop = AtomicBool::new(false);
    for (input, rows) in [("resp.body cont TAIL", 1), ("resp.body cont BEYOND", 0)] {
        let page = Query::compile(input).unwrap();
        let page = page.page(&reader, None, 1, 100, &stop).unwrap();
        assert_eq!(page.rows.len(), rows, "{input}");
    }
}

#[test]
fn search_reports_bodies_it_could_not_decode_completely() {
    let dir = Dir::new();
    let whole = gzip(&[b'a'; 1000]);
    let (_core, reader) = setup_with(&dir, &whole[..whole.len() - 100], Some("gzip"));
    let opts = SearchOptions {
        part: Some(Part::Body),
        side: Some(Side::Response),
        regex: true,
        case_sensitive: true,
    };
    for (pattern, hits) in [("^aaa", 1), ("a$", 0)] {
        let p = GlobalSearch::new(pattern, opts)
            .unwrap()
            .run(&reader, &AtomicBool::new(false), |_| {})
            .unwrap();
        assert_eq!((p.hits, p.cut_bodies), (hits, 1), "{pattern}");
    }
}
