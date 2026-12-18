//! Versioned, typed automation graphs. Run the executor on Tokio. Persist [Workflow], and call
//! [Workflow::validate] before saving. The executor revalidates untrusted graphs.
//!
//! Edges connect named ports. Ordinary nodes take `in` and emit `out`.
//! A condition routes `in` to either `true` or `false` according to `test`.
//! Nodes missing a value on an inactive branch are skipped, including sends.
//! Inputs read the selected value of their declared type. Passive runs bind
//! both request and response. Hosts should exclude workflow-originated traffic
//! from passive dispatch to avoid feedback loops.
//!
//! Script nodes bind `input` for scalar, blob and list data, or `request` /
//! `response` for messages. Returning the same message type publishes staged
//! edits. Otherwise the final expression supplies the declared output.
//! JSON encode/decode quotes/unquotes text as a JSON string. Binary codecs
//! convert between Bytes and Text. Regex extraction returns a list of strings.

mod execute;
pub use execute::{Cancellation, Executor, NodeResult, Run};
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::script;
use crate::net::{ParsedRequest, ParsedResponse};
use serde::{Deserialize, Serialize};

pub const FORMAT_VERSION: u32 = 1;
pub type NodeId = u32;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum PortType {
    Bytes,
    Text,
    Request,
    Response,
    Bool,
    Number,
    List,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Value {
    Bytes(Vec<u8>),
    Text(String),
    Request(#[serde(with = "request_wire")] ParsedRequest),
    Response(#[serde(with = "response_wire")] ParsedResponse),
    Bool(bool),
    Number(i64),
    List(Vec<Value>),
}

// The shared net types are not serde models. Persist their HTTP wire format.
macro_rules! wire {
    ($module:ident,$ty:ident) => {
        mod $module {
            use super::*;
            pub fn serialize<S: serde::Serializer>(v: &$ty, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_bytes(&v.to_bytes())
            }
            pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<$ty, D::Error> {
                $ty::parse(&Vec::<u8>::deserialize(d)?).map_err(serde::de::Error::custom)
            }
        }
    };
}
wire!(request_wire, ParsedRequest);
wire!(response_wire, ParsedResponse);

impl Value {
    pub fn ty(&self) -> PortType {
        match self {
            Self::Bytes(_) => PortType::Bytes,
            Self::Text(_) => PortType::Text,
            Self::Request(_) => PortType::Request,
            Self::Response(_) => PortType::Response,
            Self::Bool(_) => PortType::Bool,
            Self::Number(_) => PortType::Number,
            Self::List(_) => PortType::List,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Codec {
    Base64,
    Url,
    Hex,
    Json,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum NodeKind {
    Input(PortType),
    Encode(Codec),
    Decode(Codec),
    RegexExtract {
        pattern: String,
        group: usize,
    },
    Condition(PortType),
    Script {
        source: String,
        input: PortType,
        output: PortType,
    },
    /// The endpoint is fixed by the graph, never inferred from captured headers.
    SendRequest {
        origin: String,
    },
    SetVariable {
        name: String,
        ty: PortType,
    },
    Output(PortType),
    Notify,
}

pub type Ports = BTreeMap<&'static str, PortType>;
impl NodeKind {
    pub fn inputs(&self) -> Ports {
        use PortType::*;
        let ty = match self {
            Self::Input(_) => return Ports::new(),
            Self::Encode(Codec::Json)
            | Self::Decode(_)
            | Self::RegexExtract { .. }
            | Self::Notify => Text,
            Self::Encode(_) => Bytes,
            Self::SendRequest { .. } => Request,
            Self::Condition(ty) => return Ports::from([("in", *ty), ("test", Bool)]),
            Self::Script { input, .. }
            | Self::Output(input)
            | Self::SetVariable { ty: input, .. } => *input,
        };
        Ports::from([("in", ty)])
    }
    pub fn outputs(&self) -> Ports {
        use PortType::*;
        let ty = match self {
            Self::Input(ty) | Self::SetVariable { ty, .. } | Self::Script { output: ty, .. } => *ty,
            Self::Encode(_) | Self::Decode(Codec::Json) => Text,
            Self::Decode(_) => Bytes,
            Self::RegexExtract { .. } => List,
            Self::Condition(ty) => return Ports::from([("true", *ty), ("false", *ty)]),
            Self::SendRequest { .. } => Response,
            Self::Output(_) | Self::Notify => return Ports::new(),
        };
        Ports::from([("out", ty)])
    }
    fn check(&self, kind: WorkflowKind) -> Result<(), String> {
        use PortType::*;
        match self {
            Self::Input(t) if kind == WorkflowKind::Passive && !matches!(t, Request | Response) => {
                Err("passive inputs must be request or response".into())
            }
            Self::RegexExtract { pattern, group }
                if *group >= script::regex(pattern)?.captures_len() =>
            {
                Err("no such capture group".into())
            }
            Self::SendRequest { origin } => execute::target(origin).map(drop),
            Self::SetVariable { name, .. } if name.trim().is_empty() => {
                Err("empty variable name".into())
            }
            Self::Script {
                source,
                input,
                output,
            } => {
                if matches!(output, Request | Response) && input != output {
                    return Err("message output must match input".into());
                }
                script::validate(source).map_err(|e| e.to_string())
            }
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Position {
    pub x: f32,
    pub y: f32,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub id: NodeId,
    pub position: Position,
    pub kind: NodeKind,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edge {
    pub from: NodeId,
    pub output: String,
    pub to: NodeId,
    pub input: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkflowKind {
    Manual,
    Passive,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Workflow {
    pub version: u32,
    pub name: String,
    pub kind: WorkflowKind,
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationError {
    pub node: Option<NodeId>,
    pub message: String,
}

impl Workflow {
    /// Returns stable topological order, or diagnostics keyed by affected node.
    pub fn validate(&self) -> Result<Vec<NodeId>, Vec<ValidationError>> {
        let mut errors = vec![];
        let mut error = |node, message: &str| {
            errors.push(ValidationError {
                node,
                message: message.into(),
            })
        };
        if self.version != FORMAT_VERSION {
            error(None, "unsupported workflow version");
        }
        if self.nodes.is_empty() || self.nodes.len() > 512 || self.edges.len() > 1024 {
            error(None, "expected 1..512 nodes and at most 1024 edges");
            return Err(errors);
        }
        let source_size = self
            .nodes
            .iter()
            .map(|n| match &n.kind {
                NodeKind::Script { source, .. } => source.len(),
                NodeKind::RegexExtract { pattern, .. } => pattern.len(),
                _ => 0,
            })
            .sum::<usize>();
        if source_size > 1024 * 1024 {
            error(None, "workflow program text exceeds 1 MiB");
            return Err(errors);
        }
        let mut nodes = BTreeMap::new();
        let mut counts = BTreeMap::new();
        for n in &self.nodes {
            if nodes.insert(n.id, &n.kind).is_some() {
                error(Some(n.id), "duplicate node id");
            }
            if !n.position.x.is_finite() || !n.position.y.is_finite() {
                error(Some(n.id), "invalid position");
            }
            if let Err(e) = n.kind.check(self.kind) {
                error(Some(n.id), &e);
            }
            counts.insert(n.id, 0);
        }
        let mut connected = BTreeSet::new();
        let mut next = BTreeMap::<NodeId, Vec<NodeId>>::new();
        for e in &self.edges {
            let Some(from) = nodes.get(&e.from) else {
                error(Some(e.from), "missing source node");
                continue;
            };
            let Some(to) = nodes.get(&e.to) else {
                error(Some(e.to), "missing destination node");
                continue;
            };
            let Some(output) = from.outputs().get(e.output.as_str()).copied() else {
                error(Some(e.from), "unknown output port");
                continue;
            };
            let Some(input) = to.inputs().get(e.input.as_str()).copied() else {
                error(Some(e.to), "unknown input port");
                continue;
            };
            if input != output {
                error(Some(e.to), &format!("expected {input:?}, got {output:?}"));
            }
            if !connected.insert((e.to, e.input.as_str())) {
                error(Some(e.to), "multiple edges to one input");
            }
            next.entry(e.from).or_default().push(e.to);
            *counts.get_mut(&e.to).unwrap() += 1;
        }
        for (&id, node) in &nodes {
            for port in node.inputs().keys() {
                if !connected.contains(&(id, *port)) {
                    error(Some(id), &format!("missing input {port}"));
                }
            }
        }
        let mut ready: VecDeque<_> = counts
            .iter()
            .filter_map(|(&id, &n)| (n == 0).then_some(id))
            .collect();
        let mut order = vec![];
        while let Some(id) = ready.pop_front() {
            order.push(id);
            for dest in next.get(&id).into_iter().flatten() {
                let n = counts.get_mut(dest).unwrap();
                *n -= 1;
                if *n == 0 {
                    ready.push_back(*dest);
                }
            }
        }
        for (id, count) in counts {
            if count != 0 {
                error(Some(id), "cycle or dependency on cycle");
            }
        }
        if errors.is_empty() {
            Ok(order)
        } else {
            Err(errors)
        }
    }
}
