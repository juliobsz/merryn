use super::script::message::Message;
use super::*;
use crate::net::{OutboundRequest, RequestSender, RequestSource, SendOptions, Target};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rhai::{Dynamic, Scope};
use std::sync::Arc;
use tokio::sync::watch;

const MAX_VALUE: usize = 1024 * 1024;
const MAX_RUN: usize = 16 * MAX_VALUE;

#[derive(Clone, Debug)]
pub struct Cancellation(watch::Sender<bool>);
impl Default for Cancellation {
    fn default() -> Self {
        Self(watch::channel(false).0)
    }
}
impl Cancellation {
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }
    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }
    async fn cancelled(&self) {
        let mut rx = self.0.subscribe();
        let _ = rx.wait_for(|v| *v).await;
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum NodeResult {
    Value { port: String, value: Value },
    Skipped,
    Failed(String),
    Cancelled,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Run {
    pub results: BTreeMap<NodeId, NodeResult>,
    pub variables: BTreeMap<String, Value>,
    pub outputs: BTreeMap<NodeId, Value>,
    pub notifications: Vec<String>,
    pub log: Vec<String>,
    pub cancelled: bool,
}

#[derive(Default, Clone)]
pub struct Executor {
    /// None denies network access, even to a valid send node.
    pub sender: Option<Arc<dyn RequestSender>>,
}

pub(super) fn target(origin: &str) -> Result<Target, String> {
    let url = url::Url::parse(origin).map_err(|e| e.to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("expected HTTP(S) origin without credentials".into());
    }
    let host = match url.host().ok_or("missing host")? {
        url::Host::Ipv6(ip) => ip.to_string(),
        host => host.to_string(),
    };
    Ok(Target::new(
        host,
        url.port_or_known_default().ok_or("missing port")?,
        url.scheme() == "https",
    ))
}

impl Executor {
    pub async fn manual(
        &self,
        graph: &Workflow,
        selection: &[Value],
        cancel: &Cancellation,
    ) -> Result<Run, Vec<ValidationError>> {
        self.run(graph, WorkflowKind::Manual, selection, cancel)
            .await
    }

    pub async fn on_exchange(
        &self,
        graph: &Workflow,
        request: &ParsedRequest,
        response: &ParsedResponse,
        cancel: &Cancellation,
    ) -> Result<Run, Vec<ValidationError>> {
        // Avoid copying oversized bodies or unrelated sides of the exchange.
        let mut selection = vec![];
        for (ty, size) in [
            (PortType::Request, request.size()),
            (PortType::Response, response.size()),
        ] {
            if let Some(node) = graph.nodes.iter().find(|n| n.kind == NodeKind::Input(ty)) {
                if size > MAX_VALUE {
                    return Err(vec![ValidationError {
                        node: Some(node.id),
                        message: "passive input too large".into(),
                    }]);
                }
                selection.push(if ty == PortType::Request {
                    Value::Request(request.clone())
                } else {
                    Value::Response(response.clone())
                });
            }
        }
        self.run(graph, WorkflowKind::Passive, &selection, cancel)
            .await
    }

    async fn run(
        &self,
        g: &Workflow,
        kind: WorkflowKind,
        values: &[Value],
        cancel: &Cancellation,
    ) -> Result<Run, Vec<ValidationError>> {
        if g.kind != kind {
            return Err(vec![ValidationError {
                node: None,
                message: "wrong workflow trigger".into(),
            }]);
        }
        let order = g.validate()?;
        let mut run = Run::default();
        let mut remaining = MAX_RUN;
        for id in order {
            // CPU-only graphs must also let task-panel cancellation make progress.
            tokio::task::yield_now().await;
            if cancel.is_cancelled() {
                run.cancelled = true;
                run.results.insert(id, NodeResult::Cancelled);
                continue;
            }
            let node = &g.nodes.iter().find(|n| n.id == id).unwrap().kind;
            let mut args = BTreeMap::new();
            for e in g.edges.iter().filter(|e| e.to == id) {
                if let Some(NodeResult::Value { port, value }) = run.results.get(&e.from)
                    && *port == e.output
                {
                    args.insert(e.input.as_str(), value);
                }
            }
            let result = if args.len() != node.inputs().len() {
                NodeResult::Skipped
            } else {
                let log_start = run.log.len();
                let evaluated = tokio::select! {
                    biased;
                    _=cancel.cancelled()=>None,
                    value=self.evaluate(node,values,args,&mut run.log,id)=>Some(value),
                };
                match evaluated {
                    None => {
                        run.cancelled = true;
                        NodeResult::Cancelled
                    }
                    Some(Err(e)) => NodeResult::Failed(e),
                    Some(Ok((port, value))) => {
                        let size = value.size();
                        let logs = run.log[log_start..].iter().map(String::len).sum::<usize>();
                        if size > MAX_VALUE || size + logs > remaining {
                            run.log.truncate(log_start);
                            NodeResult::Failed("workflow data limit exceeded".into())
                        } else {
                            remaining -= size + logs;
                            match node {
                                NodeKind::SetVariable { name, .. } => {
                                    run.variables.insert(name.clone(), value.clone());
                                }
                                NodeKind::Output(_) => {
                                    run.outputs.insert(id, value.clone());
                                }
                                NodeKind::Notify => {
                                    if let Value::Text(s) = &value {
                                        run.notifications.push(s.clone());
                                    }
                                }
                                _ => {}
                            }
                            NodeResult::Value {
                                port: port.into(),
                                value,
                            }
                        }
                    }
                }
            };
            let status = match &result {
                NodeResult::Value { port, .. } => port,
                NodeResult::Skipped => "skipped",
                NodeResult::Failed(e) => e,
                NodeResult::Cancelled => "cancelled",
            };
            run.log.push(format!("{id}: {status}"));
            run.results.insert(id, result);
        }
        if run.cancelled {
            run.log.push("cancelled".into());
        }
        Ok(run)
    }

    async fn evaluate(
        &self,
        node: &NodeKind,
        values: &[Value],
        args: BTreeMap<&str, &Value>,
        log: &mut Vec<String>,
        id: NodeId,
    ) -> Result<(&'static str, Value), String> {
        if let NodeKind::Input(ty) = node {
            let item = values
                .iter()
                .find(|v| v.ty() == *ty)
                .ok_or("missing selected value")?;
            if item.size() > MAX_VALUE {
                return Err("input too large".into());
            }
            return Ok(("out", item.clone()));
        }
        let v = args["in"];
        let value = match (node, v) {
            (NodeKind::Encode(Codec::Json), Value::Text(s)) => {
                Value::Text(serde_json::to_string(s).map_err(|e| e.to_string())?)
            }
            (NodeKind::Encode(codec), Value::Bytes(b)) => Value::Text(match codec {
                Codec::Base64 => STANDARD.encode(b),
                Codec::Url => script::encode_url(b),
                Codec::Hex => hex::encode(b),
                Codec::Json => unreachable!(),
            }),
            (NodeKind::Decode(codec), Value::Text(s)) => match codec {
                Codec::Json => Value::Text(serde_json::from_str(s).map_err(|e| e.to_string())?),
                Codec::Base64 => Value::Bytes(STANDARD.decode(s).map_err(|e| e.to_string())?),
                Codec::Hex => Value::Bytes(hex::decode(s).map_err(|e| e.to_string())?),
                Codec::Url => Value::Bytes(script::decode_url(s)?),
            },
            (NodeKind::RegexExtract { pattern, group }, Value::Text(s)) => {
                let start = std::time::Instant::now();
                let mut out = vec![];
                for (i, caps) in script::regex(pattern)?.captures_iter(s).enumerate() {
                    if start.elapsed() >= script::Limits::default().timeout {
                        return Err("regex extraction timeout".into());
                    }
                    if i >= 4096 {
                        return Err("too many regex matches".into());
                    }
                    if let Some(m) = caps.get(*group) {
                        out.push(Value::Text(m.as_str().into()));
                    }
                }
                Value::List(out)
            }
            (NodeKind::Condition(_), _) => {
                let port = if args["test"] == &Value::Bool(true) {
                    "true"
                } else {
                    "false"
                };
                return Ok((port, v.clone()));
            }
            (NodeKind::SendRequest { origin }, Value::Request(req)) => {
                let sender = self
                    .sender
                    .as_ref()
                    .ok_or("network capability unavailable")?;
                let outbound = OutboundRequest {
                    target: target(origin)?,
                    source: RequestSource::Workflow,
                    raw: req.to_bytes(),
                    options: SendOptions {
                        max_response_bytes: MAX_VALUE,
                        ignore_tls_errors: false,
                        ..Default::default()
                    },
                };
                let response = sender.send(outbound).await.map_err(|e| e.to_string())?;
                if response.raw.len() > MAX_VALUE {
                    return Err("response too large".into());
                }
                Value::Response(response.parsed().ok_or("invalid HTTP response")?)
            }
            (NodeKind::Script { source, output, .. }, _) => {
                let (source, input, output) = (source.clone(), v.clone(), *output);
                let (out, lines) =
                    tokio::task::spawn_blocking(move || evaluate_script(&source, input, output))
                        .await
                        .map_err(|e| e.to_string())??;
                log.extend(lines.into_iter().map(|line| format!("{id}: {line}")));
                out
            }
            (NodeKind::SetVariable { .. } | NodeKind::Output(_) | NodeKind::Notify, _) => v.clone(),
            _ => return Err("unexpected node argument".into()),
        };
        Ok(("out", value))
    }
}

impl Value {
    fn size(&self) -> usize {
        std::mem::size_of::<Value>()
            + match self {
                Self::Text(s) => s.len(),
                Self::Bytes(b) => b.len(),
                Self::Request(r) => r.size(),
                Self::Response(r) => r.size(),
                Self::List(list) => list.iter().map(Value::size).sum(),
                _ => 0,
            }
    }

    fn dynamic(&self) -> Result<Dynamic, String> {
        Ok(match self {
            Self::Text(s) => Dynamic::from(s.clone()),
            Self::Bool(b) => Dynamic::from(*b),
            Self::Bytes(b) => Dynamic::from_blob(b.clone()),
            Self::Number(n) => Dynamic::from(*n),
            Self::List(items) => {
                Dynamic::from_array(items.iter().map(Self::dynamic).collect::<Result<_, _>>()?)
            }
            _ => return Err("messages cannot be nested in script inputs".into()),
        })
    }

    fn from_dynamic(v: Dynamic) -> Result<Self, String> {
        if v.is::<bool>() {
            Ok(Self::Bool(v.cast()))
        } else if v.is::<i64>() {
            Ok(Self::Number(v.cast()))
        } else if v.is_string() {
            Ok(Self::Text(v.cast()))
        } else if v.is_blob() {
            Ok(Self::Bytes(v.cast()))
        } else if v.is_array() {
            Ok(Self::List(
                v.cast::<rhai::Array>()
                    .into_iter()
                    .map(Self::from_dynamic)
                    .collect::<Result<_, _>>()?,
            ))
        } else {
            Err("unsupported script output".into())
        }
    }
}

fn evaluate_script(
    source: &str,
    mut input: Value,
    output: PortType,
) -> Result<(Value, Vec<String>), String> {
    let limits = script::Limits::default();
    let sandbox = script::Sandbox::new(limits);
    let mut scope = Scope::new();
    let (mut req, mut res) = match &mut input {
        Value::Request(r) => (Some(r), None),
        Value::Response(r) => (None, Some(r)),
        item => {
            let value = item.dynamic()?;
            sandbox
                .engine
                .ensure_data_size_within_limits(&value)
                .map_err(|e| e.to_string())?;
            scope.push_dynamic("input", value);
            (None, None)
        }
    };
    let messages = script::message::bind(&mut scope, req.as_deref(), res.as_deref(), limits.bytes)
        .map_err(|e| e.to_string())?;
    let (v, lines) = sandbox
        .eval(source, &mut scope)
        .map_err(|e| e.to_string())?;
    let result = if matches!(output, PortType::Request | PortType::Response) {
        messages.commit(req.take(), res.take());
        input
    } else {
        Value::from_dynamic(v)?
    };
    if result.ty() != output {
        return Err(format!("expected {output:?}, got {:?}", result.ty()));
    }
    Ok((result, lines))
}
