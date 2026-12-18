//! Schema v5: a v4 project written by the bootstrap build upgrades with a
//! recoverable snapshot, keeps its evidence, annotations, scope rules and
//! saved filters, backfills `source`/`scheme`, and then takes derived
//! revisions, single-transaction complete exchanges and tool documents.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::{env, fs, process};

use workbench_core::project::{
    CompleteExchange, CompleteResponse, DerivedRevision, ExchangeOrigin,
};
use workbench_core::{
    AnnotationColor, ExchangeState, FinishExchange, HeaderFidelity, HeaderField, ListOrder,
    MessageDirection, PROJECT_FORMAT_VERSION, Project, TerminalOutcome,
};

// Written and cleanly closed by `WorkbenchCore` at b562206 (schema v4): two
// connections (plain and inspected TLS), four exchanges (POST with a binary
// body, an opaque CONNECT, a GET and a 5000-byte PUT inside the TLS
// connection), a red note on exchange 1, scope rule `*.example.test` and the
// saved filter `posts` = `method=POST`.
const HISTORY_V4: &[u8] = include_bytes!("fixtures/b562206-history-v4.wbproj");
const PROJECT_ID: &str = "65ed387c584d484a330b36556dce0774";

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = env::temp_dir().join(format!(
            "wb-v5-{tag}-{}-{}",
            process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn body_bytes(project: &Project, id: workbench_core::BodyId) -> Vec<u8> {
    let meta = project.read_body_meta(id).unwrap();
    project
        .read_body_range(id, 0, meta.committed_len as usize)
        .unwrap()
        .bytes
}

#[test]
fn v4_fixture_upgrades_to_v5_and_takes_new_records() {
    let dir = TempDir::new("upgrade");
    let path = dir.0.join("history.wbproj");
    fs::write(&path, HISTORY_V4).unwrap();

    let mut project = Project::open(&path).unwrap();
    assert_eq!(project.info().format_version, PROJECT_FORMAT_VERSION);
    assert_eq!(project.info().id.as_str(), PROJECT_ID);
    let backup = project
        .pre_upgrade_backup()
        .expect("v4 → v5 creates a snapshot")
        .to_path_buf();
    assert!(backup.to_string_lossy().ends_with(".v4.backup"));

    // Evidence and backfilled provenance.
    let rows = project
        .list_exchanges(ListOrder::Ascending, None, None)
        .unwrap();
    let shape: Vec<_> = rows
        .iter()
        .map(|s| (s.method.as_str(), s.source.as_str(), s.scheme.as_deref()))
        .collect();
    assert_eq!(
        shape,
        [
            ("POST", "proxy", Some("http")),
            ("CONNECT", "proxy", None),
            ("GET", "proxy", Some("https")),
            ("PUT", "proxy", Some("https")),
        ]
    );
    let post = project.read_exchange(rows[0].id).unwrap();
    assert_eq!(
        body_bytes(&project, post.request.body.as_ref().unwrap().id),
        b"user=a&pw=\x00\xff"
    );
    assert_eq!(post.request.headers.len(), 3);
    assert_eq!(
        post.request.method, None,
        "originals keep no derived fields"
    );
    let put = project.read_exchange(rows[3].id).unwrap();
    assert_eq!(
        body_bytes(&project, put.request.body.as_ref().unwrap().id),
        vec![7u8; 5000]
    );
    let note = project.read_annotation(rows[0].id).unwrap().unwrap();
    assert_eq!(note.annotation.color, Some(AnnotationColor::Red));
    assert_eq!(note.annotation.note, "login form");
    assert_eq!(project.scope_rules().unwrap().len(), 1);
    assert_eq!(project.saved_history_filters().unwrap()[0].name, "posts");

    // Derived revision of the GET request: the original stays.
    let get = rows[2].id;
    let derived = project
        .record_derived_revision(&DerivedRevision {
            exchange_id: get,
            direction: MessageDirection::Request,
            source_revision_id: None,
            method: Some("POST".into()),
            target: Some("/api/v2".into()),
            status_code: None,
            reason_phrase: None,
            protocol_version: "HTTP/1.1".into(),
            headers: vec![HeaderField::text("Host", "secure.example.test")],
            body: Some(b"edited".to_vec()),
            applied_by: "match-replace".into(),
            recorded_at_ms: 1_800_000_010_000,
        })
        .unwrap();
    let revisions = project.list_revisions(get).unwrap();
    assert_eq!(revisions.len(), 3, "request, derived request, response");
    assert_eq!(revisions[0].source_revision_id, None);
    assert_eq!(revisions[1].id, derived);
    assert_eq!(revisions[1].source_revision_id, Some(revisions[0].id));
    assert_eq!(revisions[1].method.as_deref(), Some("POST"));
    assert_eq!(revisions[1].target.as_deref(), Some("/api/v2"));
    assert_eq!(revisions[1].applied_by.as_deref(), Some("match-replace"));
    assert_eq!(
        body_bytes(&project, revisions[1].body.as_ref().unwrap().id),
        b"edited"
    );
    assert_eq!(revisions[2].direction, MessageDirection::Response);
    // `read_exchange` still returns the captured original.
    assert_eq!(
        project.read_exchange(get).unwrap().request.id,
        revisions[0].id
    );

    // One-transaction complete exchange from a tool.
    let recorded = project
        .record_complete_exchange(&CompleteExchange {
            origin: ExchangeOrigin {
                source: "replay".into(),
                source_ref: Some("tab-1".into()),
                origin_exchange_id: Some(get),
                scheme: Some("https".into()),
            },
            connection_id: None,
            method: "GET".into(),
            authority: "secure.example.test".into(),
            path: "/again".into(),
            protocol_version: "HTTP/1.1".into(),
            request_headers: vec![HeaderField::text("Host", "secure.example.test")],
            request_body: None,
            fidelity: HeaderFidelity::WireObserved,
            started_at_ms: 1_800_000_020_000,
            response: Some(CompleteResponse {
                status_code: 201,
                reason_phrase: Some("Created".into()),
                protocol_version: "HTTP/1.1".into(),
                headers: vec![HeaderField::text("Content-Length", "3")],
                body: Some(b"yes".to_vec()),
                recorded_at_ms: 1_800_000_020_005,
            }),
            finish: FinishExchange::complete(Some(1_800_000_020_006), Some(6)),
        })
        .unwrap();
    assert_eq!(recorded.seq, 5);
    let detail = project.read_exchange(recorded.exchange_id).unwrap();
    assert_eq!(detail.summary.state, ExchangeState::Complete);
    assert_eq!(detail.summary.status_code, Some(201));
    assert_eq!(detail.summary.source, "replay");
    let response = detail.response.unwrap();
    assert_eq!(body_bytes(&project, response.body.unwrap().id), b"yes");
    let origin = project.read_exchange_origin(recorded.exchange_id).unwrap();
    assert_eq!(origin.source_ref.as_deref(), Some("tab-1"));
    assert_eq!(origin.origin_exchange_id, Some(get));
    let replays = project
        .list_exchanges_by_source("replay", ListOrder::Descending, None, None)
        .unwrap();
    assert_eq!(
        replays.iter().map(|s| s.id).collect::<Vec<_>>(),
        [recorded.exchange_id]
    );
    assert_eq!(
        project
            .list_exchanges_by_source("proxy", ListOrder::Ascending, Some(2), Some(1))
            .unwrap()
            .iter()
            .map(|s| s.seq)
            .collect::<Vec<_>>(),
        [2, 3]
    );
    // A failed send without a response is stored too.
    let failed = project
        .record_complete_exchange(&CompleteExchange {
            origin: ExchangeOrigin::new("fuzzer"),
            connection_id: None,
            method: "GET".into(),
            authority: "down.test".into(),
            path: "/".into(),
            protocol_version: "HTTP/1.1".into(),
            request_headers: Vec::new(),
            request_body: Some(Vec::new()),
            fidelity: HeaderFidelity::WireObserved,
            started_at_ms: 1,
            response: None,
            finish: FinishExchange {
                outcome: TerminalOutcome::Failed,
                ended_at_ms: Some(2),
                duration_ms: Some(1),
                error_category: Some(workbench_core::ErrorCategory::UpstreamConnectFailed),
                reason: Some("refused".into()),
            },
        })
        .unwrap();
    let failed = project.read_exchange(failed.exchange_id).unwrap();
    assert_eq!(failed.summary.state, ExchangeState::Failed);
    assert_eq!(failed.summary.scheme.as_deref(), Some("http"));
    assert!(
        project
            .record_complete_exchange(&CompleteExchange {
                origin: ExchangeOrigin::new("Bad Source"),
                ..CompleteExchange {
                    origin: ExchangeOrigin::new("x"),
                    connection_id: None,
                    method: "GET".into(),
                    authority: "a".into(),
                    path: "/".into(),
                    protocol_version: "HTTP/1.1".into(),
                    request_headers: Vec::new(),
                    request_body: None,
                    fidelity: HeaderFidelity::WireObserved,
                    started_at_ms: 1,
                    response: None,
                    finish: FinishExchange {
                        outcome: TerminalOutcome::Failed,
                        ended_at_ms: None,
                        duration_ms: None,
                        error_category: None,
                        reason: None,
                    },
                }
            })
            .is_err(),
        "sources are validated"
    );

    // Tool documents persist across reopen.
    project
        .tool_store()
        .put("proxy.settings", "current", &vec!["a", "b"])
        .unwrap();
    project.close().unwrap();
    let project = Project::open(&path).unwrap();
    assert!(project.pre_upgrade_backup().is_none());
    assert_eq!(
        project
            .tool_store()
            .get::<Vec<String>>("proxy.settings", "current")
            .unwrap(),
        Some(vec!["a".to_string(), "b".to_string()])
    );
    assert_eq!(project.exchange_count().unwrap(), 6);
    assert_eq!(project.list_revisions(get).unwrap().len(), 3);
    let reader = project.open_reader().unwrap();
    assert_eq!(reader.list_revisions(get).unwrap().len(), 3);
    assert_eq!(
        reader
            .list_exchanges_by_source("fuzzer", ListOrder::Descending, None, None)
            .unwrap()
            .len(),
        1
    );
    drop(reader);
    project.close().unwrap();

    // The snapshot is a genuine v4 project that opens (and upgrades) too.
    let restored = dir.0.join("restored.wbproj");
    fs::copy(&backup, &restored).unwrap();
    let project = Project::open(&restored).unwrap();
    assert_eq!(project.exchange_count().unwrap(), 4);
    project.close().unwrap();
}
