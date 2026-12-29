use super::*;
use crate::net::{
    OutboundRequest, OutboundResponse, ParsedResponse, RequestSender, RequestSource, SendError,
    SendFuture, SendOptions, Target,
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

#[test]
fn entropy_and_bits() {
    let a = analyze(&["00", "01", "00", "01"], Representation::Hex).unwrap();
    assert_eq!(a.positions[0].entropy_bits, 0.);
    assert_eq!(a.positions[1].entropy_bits, 1.);
    assert_eq!(a.positions[1].chi_square, 0.);
    assert_eq!(a.bits.len(), 8);
    assert_eq!(a.bits[7].ones, 2);
    assert_eq!(a.bits[7].entropy_bits, 1.);
    assert_eq!(a.serial_correlation, Some(-1.));
    assert_eq!(a.effective_bits, 1.);
    assert_eq!(a.byte_chi_square, 508.);
    assert!(a.fips.is_none());
    assert!(!a.warnings.is_empty());
    assert!(serde_json::to_string(&a).is_ok());
}

#[test]
fn no_variation() {
    let a = analyze(&["Zg==", "Zg", "Zg=="], Representation::Base64).unwrap();
    assert_eq!(a.distinct, 1);
    assert_eq!(a.serial_correlation, None);
    assert_eq!(a.effective_bits, 0.);
    assert!(a.verdict.contains("identical"));
    let b = analyze(&["α", "βπ"], Representation::Utf8).unwrap();
    assert_eq!(b.positions.len(), 2);
    assert_eq!(b.positions[1].samples, 1);
}

#[test]
fn invalid_samples() {
    assert_eq!(
        analyze::<String>(&[], Representation::Hex),
        Err(Error::Empty)
    );
    assert_eq!(
        analyze(&["aa", "xyz"], Representation::Hex),
        Err(Error::Encoding(1))
    );
    assert_eq!(
        analyze(&["a".repeat(MAX_TOKEN_BYTES + 1)], Representation::Utf8),
        Err(Error::Limit)
    );
}

#[test]
fn fips_known_streams() {
    assert!(Fips::test(&[0; 2499]).is_none());
    let zero = Fips::test(&[0; 2500]).unwrap();
    assert_eq!(zero.longest, 20000);
    assert_eq!(zero.runs[0], [0, 0, 0, 0, 0, 1]);
    assert_eq!(zero.poker, 75000.);
    assert!(!zero.passed());
    let alt = Fips::test(&[0xaa; 2501]).unwrap();
    assert_eq!(alt.runs, [[10000, 0, 0, 0, 0, 0]; 2]);
    assert!(alt.monobit_pass && alt.long_run_pass && !alt.runs_pass && !alt.poker_pass);
    use sha2::{Digest, Sha256};
    let uniform: Vec<u8> = (0u32..80)
        .flat_map(|i| Sha256::digest(i.to_be_bytes()))
        .collect();
    let f = Fips::test(&uniform).unwrap();
    assert!(f.passed(), "{f:?}");
}

#[test]
fn extract_sources() {
    let r=ParsedResponse::parse(b"HTTP/1.1 200 OK\r\nSet-Cookie: x=ignore\r\nSet-Cookie: id=\"a=b\"; Secure\r\nX-Nonce: 1234\r\n\r\n{\"items\":[{\"id\":\"abc\"}]}").unwrap();
    for (rule, want) in [
        (Extraction::Cookie("id".into()), "a=b"),
        (Extraction::Header("x-nonce".into()), "1234"),
        (
            Extraction::Regex {
                pattern: "\"id\":\"([a-z]+)\"".into(),
                group: 1,
            },
            "abc",
        ),
        (
            Extraction::Delimiters {
                start: "\"id\":\"".into(),
                end: "\"".into(),
            },
            "abc",
        ),
        (
            Extraction::Delimiters {
                start: "\"id\":\"".into(),
                end: String::new(),
            },
            "abc\"}]}",
        ),
        (
            Extraction::Delimiters {
                start: String::new(),
                end: "\":".into(),
            },
            "{\"items",
        ),
        (Extraction::JsonPath("$.items[0].id".into()), "abc"),
        (Extraction::JsonPath("/items/0/id".into()), "abc"),
    ] {
        assert_eq!(rule.extract(&r).unwrap(), want)
    }
    assert!(matches!(
        Extraction::Delimiters {
            start: String::new(),
            end: String::new(),
        }
        .extract(&r),
        Err(Error::Rule(_))
    ));
    assert_eq!(
        Extraction::Delimiters {
            start: "missing".into(),
            end: "\"".into(),
        }
        .extract(&r),
        Err(Error::Missing)
    );
    assert_eq!(
        Extraction::Cookie("ID".into()).extract(&r),
        Err(Error::Missing)
    );
    assert!(matches!(
        Extraction::Regex {
            pattern: "(".into(),
            group: 1
        }
        .extract(&r),
        Err(Error::Rule(_))
    ));
}

#[derive(Default)]
struct Fake {
    calls: AtomicUsize,
    wait: bool,
    fail: bool,
    started: tokio::sync::Notify,
}

impl RequestSender for Fake {
    fn send(&self, r: OutboundRequest) -> SendFuture<'_> {
        assert_eq!(r.source, RequestSource::Sequencer);
        let id = self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if id > 0 {
                self.started.notify_one();
                if self.wait {
                    std::future::pending::<()>().await
                }
                if self.fail {
                    return Err(SendError::Timeout);
                }
            }
            Ok(OutboundResponse {
                raw: format!("HTTP/1.1 200 OK\r\nX-Test: {id}\r\n\r\n").into_bytes(),
                elapsed: Duration::ZERO,
                exchange_id: None,
            })
        })
    }
}

fn request() -> OutboundRequest {
    OutboundRequest {
        target: Target::new("example.test", 443, true),
        source: RequestSource::Other,
        raw: b"GET / HTTP/1.1\r\n\r\n".to_vec(),
        options: SendOptions::default(),
    }
}

fn config() -> Config {
    Config {
        count: 3,
        extraction: Extraction::Header("x-test".into()),
        concurrency: 1,
        delay_ms: 0,
    }
}

#[tokio::test]
async fn collector_completion() {
    let (control, task) = collect(Arc::new(Fake::default()), request(), config());
    let sample = task.await;
    assert_eq!(sample.tokens, ["0", "1", "2"]);
    assert_eq!(sample.progress, control.snapshot());
    assert!(sample.progress.finished && !sample.progress.cancelled);
    assert!(sample.error.is_none());
}

#[tokio::test]
async fn cancel_interrupts_pending_send() {
    let fake = Arc::new(Fake {
        wait: true,
        ..Default::default()
    });
    let (control, task) = collect(fake.clone(), request(), config());
    let task = tokio::spawn(task);
    tokio::time::timeout(Duration::from_secs(2), fake.started.notified())
        .await
        .unwrap();
    assert_eq!(control.snapshot().completed, 1);
    control.cancel();
    let sample = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sample.tokens, ["0"]);
    assert!(sample.progress.cancelled && sample.progress.finished);
    assert!(sample.error.is_none());
}

#[tokio::test]
async fn collection_failures() {
    let fake = Arc::new(Fake {
        fail: true,
        ..Default::default()
    });
    let mut invalid = config();
    invalid.count = MAX_TOKENS + 1;
    let (_control, task) = collect(fake.clone(), request(), invalid);
    assert_eq!(task.await.error, Some(Error::Limit));
    assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
    let (_control, task) = collect(fake, request(), config());
    let sample = task.await;
    assert_eq!(sample.tokens, ["0"]);
    assert!(matches!(sample.error, Some(Error::Send(_))));
}

#[tokio::test]
async fn cancelled_before_start_does_not_call_sender() {
    let fake = Arc::new(Fake::default());
    let (control, task) = collect(fake.clone(), request(), config());
    control.cancel();
    assert!(task.await.progress.cancelled);
    assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn task_handle_supports_concurrency_delay_and_cancel() {
    use crate::tasks::{TaskKind, TaskRegistry};
    let registry = TaskRegistry::default();
    let handle = registry.start(TaskKind::Sequencer, "Live capture", None);
    let fake = Arc::new(Fake::default());
    let mut seen = Vec::new();
    let cfg = Config {
        count: 6,
        extraction: Extraction::Header("x-test".into()),
        concurrency: 3,
        delay_ms: 5,
    };
    let sample = collect_with_task(fake.clone(), request(), cfg, &handle, |tok, _| {
        seen.push(tok.to_string());
    })
    .await;
    handle.finish(Ok(()));
    assert_eq!(sample.tokens.len(), 6);
    assert_eq!(seen.len(), 6);
    assert!(sample.error.is_none());
    assert!(!sample.progress.cancelled);
    assert_eq!(registry.snapshot()[0].done, 6);

    // Invalid concurrency / delay limits are rejected without sending.
    let fake2 = Arc::new(Fake::default());
    let h2 = registry.start(TaskKind::Sequencer, "Bad limits", None);
    let bad = Config {
        count: 2,
        extraction: Extraction::Header("x-test".into()),
        concurrency: 0,
        delay_ms: 0,
    };
    let res = collect_with_task(fake2.clone(), request(), bad, &h2, |_, _| {}).await;
    h2.finish(Ok(()));
    assert_eq!(res.error, Some(Error::Limit));
    assert_eq!(fake2.calls.load(Ordering::SeqCst), 0);
}
