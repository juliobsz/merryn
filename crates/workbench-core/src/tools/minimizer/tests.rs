use super::*;
use crate::net::{OutboundResponse, ParsedRequest, RequestSource, SendFuture, Target};

const OK: &[u8] = b"HTTP/1.1 200 OK\r\n\r\nstable";
fn baseline() -> ParsedResponse {
    ParsedResponse::parse(OK).unwrap()
}
fn request(raw: &[u8]) -> OutboundRequest {
    OutboundRequest {
        raw: raw.to_vec(),
        target: Target::new("example.test", 443, true),
        source: RequestSource::Replay,
        options: Default::default(),
    }
}

struct Fake(fn(&ParsedRequest) -> Result<&'static [u8], SendError>);
impl RequestSender for Fake {
    fn send(&self, req: OutboundRequest) -> SendFuture<'_> {
        Box::pin(async move {
            assert_eq!(req.target, Target::new("example.test", 443, true));
            assert_eq!(req.source, RequestSource::Replay);
            let parsed = ParsedRequest::parse(&req.raw).unwrap();
            assert_eq!(parsed.host(), Some("example.test"));
            if let Some(len) = parsed.headers.get("content-length") {
                assert_eq!(len, parsed.body.len().to_string());
            }
            let raw = (self.0)(&parsed)?.to_vec();
            Ok(OutboundResponse {
                raw,
                elapsed: Default::default(),
                exchange_id: None,
            })
        })
    }
}

#[tokio::test]
async fn retains_necessary_fields_and_fixes_length() {
    let req=request(b"POST /p?extra=x&id=42 HTTP/1.1\r\nHost: example.test\r\nX-Trace: t\r\nX-Required: y\r\nCookie: theme=dark; id=one; lang=en\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 9\r\n\r\na=1&b=two");
    let fake = Fake(|r| {
        let valid = r.query_params().contains(&("id".into(), "42".into()))
            && r.headers
                .get("cookie")
                .is_some_and(|s| s.contains("id=one"))
            && r.headers.get("x-required").is_some()
            && r.headers.get("content-type").is_some()
            && r.body.windows(5).any(|s| s == b"b=two");
        Ok(if valid {
            OK
        } else {
            b"HTTP/1.1 400 Bad\r\n\r\nstable"
        })
    });
    let job = Minimizer::new(Arc::new(fake), Config::default());
    let handle = job.handle();
    let result = job.run(req, &baseline()).await.unwrap();
    assert_eq!(result.raw,b"POST /p?id=42 HTTP/1.1\r\nHost: example.test\r\nX-Required: y\r\nCookie: id=one\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 5\r\n\r\nb=two");
    assert_eq!(result.stopped, Stop::Complete);
    assert_eq!(handle.progress().removed, 5);
    assert_eq!(handle.progress().sent, result.log.len());
    assert!(result.log.iter().any(|a| a.outcome == Outcome::Different));
}

#[tokio::test]
async fn retries_previously_required_fields_after_an_accept() {
    let req = request(b"GET /?a=1&b=2 HTTP/1.1\nHost: example.test\nCookie: x=1\n\n");
    let fake = Fake(|r| {
        Ok(if r.query() == Some("a=1") {
            b"HTTP/1.1 404 Error\n\nstable"
        } else {
            OK
        })
    });
    let result = Minimizer::new(Arc::new(fake), Config::default())
        .run(req, &baseline())
        .await
        .unwrap();
    assert_eq!(result.raw, b"GET / HTTP/1.1\nHost: example.test\n\n");
    assert_eq!(result.log.iter().filter(|a| a.name == "b").count(), 2);
}

#[tokio::test]
async fn budget_and_failures() {
    let req = request(b"GET /?x=1 HTTP/1.1\nHost: example.test\nX: v\n\n");
    for (budget, fake, expected) in [
        (0, Fake(|_| panic!()), None),
        (
            1,
            Fake(|_| Err(SendError::Timeout)),
            Some(Outcome::SendFailed("timed out".into())),
        ),
        (1, Fake(|_| Ok(b"oops")), Some(Outcome::InvalidResponse)),
    ] {
        let job = Minimizer::new(
            Arc::new(fake),
            Config {
                budget,
                ..Default::default()
            },
        );
        let result = job.run(req.clone(), &baseline()).await.unwrap();
        assert_eq!(result.log.len(), budget);
        assert_eq!(result.raw, req.raw);
        assert_eq!(result.stopped, Stop::Budget);
        assert_eq!(result.log.first().map(|a| a.outcome.clone()), expected);
    }
}

#[tokio::test]
async fn partial_success_returned_at_budget() {
    let req = request(b"GET /?x=1&x=2 HTTP/1.1\nHost: example.test\n\n");
    let job = Minimizer::new(
        Arc::new(Fake(|_| Ok(OK))),
        Config {
            budget: 1,
            ..Default::default()
        },
    );
    let result = job.run(req, &baseline()).await.unwrap();
    assert_eq!(result.stopped, Stop::Budget);
    assert_eq!(result.raw, b"GET /?x=1 HTTP/1.1\nHost: example.test\n\n");
}

#[tokio::test]
async fn never_sends_malformed_json_when_removing_leaves() {
    let req = request(
        br#"POST / HTTP/1.1
Host: example.test
Content-Type: application/json

{"arr":[1,2], "a":true, "z":"x"}"#,
    );
    let fake = Fake(|r| {
        let _: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        Ok(OK)
    });
    let result = Minimizer::new(Arc::new(fake), Config::default())
        .run(req, &baseline())
        .await
        .unwrap();
    let r = ParsedRequest::parse(&result.raw).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&r.body).unwrap(),
        serde_json::json!({})
    );
}

#[tokio::test]
async fn cancel_during_pending_send() {
    struct Pending;
    impl RequestSender for Pending {
        fn send(&self, _: OutboundRequest) -> SendFuture<'_> {
            Box::pin(std::future::pending())
        }
    }
    let job = Minimizer::new(Arc::new(Pending), Config::default());
    let handle = job.handle();
    let mut progress = handle.subscribe();
    let req = request(b"GET /?x=1 HTTP/1.1\nHost: example.test\n\n");
    let task = tokio::spawn(async move { job.run(req, &baseline()).await.unwrap() });
    progress.changed().await.unwrap();
    assert_eq!(progress.borrow().sent, 1);
    handle.cancel();
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.stopped, Stop::Cancelled);
    assert_eq!(result.log[0].outcome, Outcome::Cancelled);
    assert_eq!(handle.progress().stopped, Some(Stop::Cancelled));
}

#[test]
fn predicate_checks_status_body_length_and_bytes() {
    let mut p = SameResponse {
        status_equal: true,
        length_tolerance: Some(1),
        must_contain: Some("table".into()),
    };
    let mut candidate = baseline();
    candidate.body.push(0xff);
    assert!(p.matches(&baseline(), &candidate));
    candidate.status = 204;
    assert!(!p.matches(&baseline(), &candidate));
    p.status_equal = false;
    candidate.body.push(1);
    assert!(!p.matches(&baseline(), &candidate));
    p.length_tolerance = None;
    assert!(p.matches(&baseline(), &candidate));
    candidate.body.clear();
    assert!(!p.matches(&baseline(), &candidate));
}

#[tokio::test]
async fn required_container_accepts_inner_edits() {
    let req = request(
        br#"POST / HTTP/1.1
Host: example.test
Content-Type: application/json

{"arr":[1,2,3]}"#,
    );
    let fake = Fake(|r| {
        let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        let keep = v
            .get("arr")
            .and_then(|a| a.as_array())
            .is_some_and(|a| a.contains(&serde_json::json!(2)));
        Ok(if keep {
            OK
        } else {
            b"HTTP/1.1 400 Bad\n\nstable"
        })
    });
    let result = Minimizer::new(Arc::new(fake), Config::default())
        .run(req, &baseline())
        .await
        .unwrap();
    let r = ParsedRequest::parse(&result.raw).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&r.body).unwrap(),
        serde_json::json!({"arr":[2]})
    );
}

#[tokio::test]
async fn removes_multipart_field_preserving_boundary() {
    let imported =
        crate::tools::curl::parse_curl("curl https://example.test/ -F a=1 -F b=2").unwrap();
    let req = request(&imported.raw);
    let fake = Fake(|r| {
        let fields = inspector::inspect_request(r);
        Ok(
            if fields
                .iter()
                .any(|f| f.kind == FieldKind::Multipart && f.name == "a")
            {
                OK
            } else {
                b"HTTP/1.1 400 Bad\n\nstable"
            },
        )
    });
    let result = Minimizer::new(Arc::new(fake), Config::default())
        .run(req, &baseline())
        .await
        .unwrap();
    let fields = inspector::inspect_raw(&result.raw).unwrap();
    assert_eq!(
        fields
            .iter()
            .filter(|f| f.kind == FieldKind::Multipart)
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        ["a"]
    );
}

#[tokio::test]
async fn cancellation_before_work_and_malformed_requests_do_not_send() {
    let fake = Arc::new(Fake(|_| panic!()));
    let job = Minimizer::new(fake.clone(), Config::default());
    job.handle().cancel();
    let req = request(b"GET /?a=1 HTTP/1.1\r\nHost: example.test\r\n\r\n");
    let result = job.run(req.clone(), &baseline()).await.unwrap();
    assert_eq!(result.raw, req.raw);
    assert_eq!(result.stopped, Stop::Cancelled);
    let job = Minimizer::new(fake, Config::default());
    let handle = job.handle();
    assert_eq!(
        job.run(request(b"bad"), &baseline()).await,
        Err(EditError::InvalidMessage)
    );
    assert_eq!(handle.progress().stopped, Some(Stop::InvalidRequest));
}

#[tokio::test]
async fn run_with_task_reports_attempts_and_honors_cancel() {
    use crate::tasks::{TaskKind, TaskRegistry};
    let registry = TaskRegistry::default();
    let task = registry.start(TaskKind::Minimizer, "Minimize", None);
    let req = request(b"GET /p?a=1&b=2 HTTP/1.1\r\nHost: example.test\r\nX-Extra: 1\r\n\r\n");
    let fake = Fake(|r| {
        Ok(if r.query_params().iter().any(|(k, _)| k == "a") {
            OK
        } else {
            b"HTTP/1.1 400 Bad\r\n\r\nstable"
        })
    });
    let mut seen = Vec::new();
    let result = Minimizer::new(Arc::new(fake), Config::default())
        .run_with_task(req, &baseline(), &task, |attempt, _| {
            seen.push((attempt.name.clone(), attempt.outcome.clone()));
        })
        .await
        .unwrap();
    task.finish(Ok(()));
    assert_eq!(result.stopped, Stop::Complete);
    assert_eq!(seen.len(), result.log.len());
    assert_eq!(registry.snapshot()[0].done as usize, result.log.len());
    assert_eq!(
        result.raw,
        b"GET /p?a=1 HTTP/1.1\r\nHost: example.test\r\n\r\n"
    );

    // Task cancellation before running returns Cancelled without sending.
    let task2 = registry.start(TaskKind::Minimizer, "Cancel", None);
    registry.cancel(task2.id());
    let res = Minimizer::new(Arc::new(Fake(|_| panic!())), Config::default())
        .run_with_task(
            request(b"GET /?a=1 HTTP/1.1\r\nHost: example.test\r\n\r\n"),
            &baseline(),
            &task2,
            |_, _| {},
        )
        .await
        .unwrap();
    task2.finish(Ok(()));
    assert_eq!(res.stopped, Stop::Cancelled);
}
