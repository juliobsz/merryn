use super::*;
use crate::net::{
    OutboundRequest, OutboundResponse, RequestSender, RequestSource, SendFuture, Target,
};
use NodeKind::*;
use PortType::*;
use std::sync::{Arc, Mutex};

fn edge(from: u32, output: &str, to: u32, input: &str) -> Edge {
    Edge {
        from,
        output: output.into(),
        to,
        input: input.into(),
    }
}

fn chain(kinds: Vec<NodeKind>) -> Workflow {
    let count = kinds.len() as u32;
    Workflow {
        version: FORMAT_VERSION,
        name: "test".into(),
        kind: WorkflowKind::Manual,
        nodes: kinds
            .into_iter()
            .enumerate()
            .map(|(i, kind)| Node {
                id: i as u32,
                position: Position {
                    x: i as f32,
                    y: 1.0,
                },
                kind,
            })
            .collect(),
        edges: (1..count).map(|id| edge(id - 1, "out", id, "in")).collect(),
    }
}

async fn run(g: &Workflow, values: &[Value]) -> Run {
    Executor::default()
        .manual(g, values, &Cancellation::default())
        .await
        .unwrap()
}

#[test]
fn graph_roundtrip_and_version_guard() {
    let mut g = chain(vec![Input(Text), Output(Text)]);
    g.nodes.reverse();
    let encoded = serde_json::to_string(&g).unwrap();
    assert_eq!(serde_json::from_str::<Workflow>(&encoded).unwrap(), g);
    assert_eq!(g.validate().unwrap(), [0, 1]);
    g.version += 1;
    assert!(g.validate().is_err());
}

#[test]
fn rejects_bad_ports_types_cycles_and_missing_inputs() {
    let mut g = chain(vec![Input(Text), Condition(Number)]);
    let errors = g.validate().unwrap_err();
    assert_eq!(errors.len(), 2);
    assert!(errors.iter().all(|e| e.node == Some(1)));
    g.edges[0].output = "unknown".into();
    assert!(g.validate().unwrap_err().iter().any(|e| e.node == Some(0)));
    let var = SetVariable {
        name: "v".into(),
        ty: Text,
    };
    let mut g = chain(vec![var.clone(), var]);
    g.edges.push(edge(1, "out", 0, "in"));
    assert_eq!(g.validate().unwrap_err().len(), 2);
    let mut g = chain(vec![Input(Text), Output(Text)]);
    g.edges.push(g.edges[0].clone());
    assert!(g.validate().is_err());
    g.nodes[1].id = 0;
    assert!(g.validate().is_err());
}
#[test]
fn rejects_invalid_configs_before_running() {
    for kind in [
        RegexExtract {
            pattern: "(".into(),
            group: 0,
        },
        RegexExtract {
            pattern: "a".into(),
            group: 1,
        },
        Script {
            source: "let".into(),
            input: Text,
            output: Bool,
        },
        SetVariable {
            name: "".into(),
            ty: Text,
        },
    ] {
        assert!(chain(vec![Input(Text), kind]).validate().is_err());
    }
    for origin in ["file:///tmp", "https://x/path", "http://u:p@x"] {
        assert!(
            chain(vec![
                Input(Request),
                SendRequest {
                    origin: origin.into()
                }
            ])
            .validate()
            .is_err()
        );
    }
}

#[tokio::test]
async fn codecs_round_trip_binary_and_json() {
    for codec in [Codec::Base64, Codec::Url, Codec::Hex, Codec::Json] {
        let v = if codec == Codec::Json {
            Value::Text("quote\"\n".into())
        } else {
            Value::Bytes(vec![0, 255, 37, 43])
        };
        let g = chain(vec![
            Input(v.ty()),
            Encode(codec),
            Decode(codec),
            Output(v.ty()),
        ]);
        assert_eq!(run(&g, std::slice::from_ref(&v)).await.outputs[&3], v);
    }
}
#[tokio::test]
async fn extract_list_script_variable_notification_and_failure_log() {
    let mut g = chain(vec![
        Input(Text),
        RegexExtract {
            pattern: "id=(.)".into(),
            group: 1,
        },
        Script {
            source: r#"log("picked"); input[1]"#.into(),
            input: List,
            output: Text,
        },
        SetVariable {
            name: "result".into(),
            ty: Text,
        },
        Notify,
    ]);
    let out = run(&g, &[Value::Text("id=a id=b".into())]).await;
    assert_eq!(out.notifications, ["b"]);
    assert_eq!(out.variables["result"], Value::Text("b".into()));
    assert!(out.log.iter().any(|l| l.contains("picked")));
    g.nodes[2].kind = Script {
        source: "42".into(),
        input: List,
        output: Text,
    };
    let out = run(&g, &[Value::Text("".into())]).await;
    assert!(matches!(out.results[&2], NodeResult::Failed(_)));
    assert_eq!(out.results[&3], NodeResult::Skipped);
    assert!(out.notifications.is_empty());
}

#[tokio::test]
async fn condition_routes_only_selected_branch() {
    let mut g = chain(vec![
        Input(Text),
        Condition(Text),
        Notify,
        Notify,
        Input(Bool),
    ]);
    g.edges = vec![
        edge(0, "out", 1, "in"),
        edge(4, "out", 1, "test"),
        edge(1, "true", 2, "in"),
        edge(1, "false", 3, "in"),
    ];
    for test in [false, true] {
        let out = run(&g, &[Value::Text("ran".into()), Value::Bool(test)]).await;
        assert_eq!(out.notifications, ["ran"]);
        assert_eq!(
            out.results[&(if test { 3 } else { 2 })],
            NodeResult::Skipped
        );
    }
}

fn req() -> ParsedRequest {
    ParsedRequest::parse(b"GET / HTTP/1.1\r\nHost: test\r\n\r\n").unwrap()
}
fn res() -> ParsedResponse {
    ParsedResponse::parse(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap()
}

#[tokio::test]
async fn passive_exchanges_bind_messages_and_roundtrip_results() {
    let mut g = chain(vec![
        Input(Response),
        Script {
            source: "response.status".into(),
            input: Response,
            output: Number,
        },
        Output(Number),
    ]);
    g.kind = WorkflowKind::Passive;
    let exec = Executor::default();
    let cancel = Cancellation::default();
    assert!(exec.manual(&g, &[], &cancel).await.is_err());
    let out = exec.on_exchange(&g, &req(), &res(), &cancel).await.unwrap();
    assert_eq!(out.outputs[&2], Value::Number(204));
    assert_eq!(
        serde_json::from_slice::<Run>(&serde_json::to_vec(&out).unwrap()).unwrap(),
        out
    );
}

struct Fake {
    sent: Mutex<Vec<OutboundRequest>>,
    cancel: Option<Cancellation>,
}
impl RequestSender for Fake {
    fn send(&self, r: OutboundRequest) -> SendFuture<'_> {
        self.sent.lock().unwrap().push(r);
        Box::pin(async move {
            if let Some(c) = &self.cancel {
                c.cancel();
                std::future::pending::<()>().await;
            }
            Ok(OutboundResponse {
                raw: res().to_bytes(),
                elapsed: Default::default(),
                exchange_id: None,
            })
        })
    }
}
fn send_graph() -> Workflow {
    chain(vec![
        Input(Request),
        Script {
            source: r#"request.path="/changed";"#.into(),
            input: Request,
            output: Request,
        },
        SendRequest {
            origin: "https://example.test:9443".into(),
        },
        Output(Response),
    ])
}
#[tokio::test]
async fn sender_is_optional_and_receives_transformed_request() {
    let g = send_graph();
    let values = [Value::Request(req())];
    assert!(matches!(
        run(&g, &values).await.results[&2],
        NodeResult::Failed(_)
    ));
    let fake = Arc::new(Fake {
        sent: Mutex::default(),
        cancel: None,
    });
    let exec = Executor {
        sender: Some(fake.clone()),
    };
    let out = exec
        .manual(&g, &values, &Cancellation::default())
        .await
        .unwrap();
    assert_eq!(out.outputs[&3], Value::Response(res()));
    let sent = fake.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].target, Target::new("example.test", 9443, true));
    assert_eq!(sent[0].source, RequestSource::Workflow);
    assert!(sent[0].raw.starts_with(b"GET /changed "));
}
#[tokio::test]
async fn cancellation_interrupts_pending_send_and_prevents_next_run() {
    let c = Cancellation::default();
    let fake = Arc::new(Fake {
        sent: Mutex::default(),
        cancel: Some(c.clone()),
    });
    let exec = Executor {
        sender: Some(fake.clone()),
    };
    for _ in 0..2 {
        let g = send_graph();
        let selection = [Value::Request(req())];
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            exec.manual(&g, &selection, &c),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(out.cancelled);
        assert!(out.outputs.is_empty());
        assert_eq!(out.results[&2], NodeResult::Cancelled);
    }
    assert_eq!(fake.sent.lock().unwrap().len(), 1);
}
