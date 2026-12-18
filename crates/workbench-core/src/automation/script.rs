//! Isolated Rhai programs over the shared HTTP message types.
//!
//! A fresh scope is created for every call. Only provided messages are bound.
//! `request.url` is the HTTP request target (possibly origin-form). Both
//! objects have `header(name)`, `set_header(name, value)`, `remove_header(name)`,
//! `body` (lossy UTF-8) and `bytes` (blob). Requests also expose `method`, `path`,
//! `query(name)`, `set_query(name,value)` and `remove_query(name)`. Responses
//! expose `status`. Only successful transforms publish edits.
//!
//! Filters return a bool. Analyzers return e.g. `[#{text: "Check caching"}]`.
//! Helpers include `base64_encode`, `hex_encode`, `url_encode` and corresponding
//! `_decode` functions, `sha256`, `md5`, `json_parse`, `json_stringify`,
//! `regex_match(text, pattern)`, `regex_replace(text, pattern, replacement)`
//! and `log(text)`. Binary decoders return blobs, except URL decoding returns
//! text. Use `utf8(blob)` to require well-formed UTF-8.
//!
//! Limits are cooperative interpreter and data limits. Rhai limits arrays
//! and blobs to 4096 elements and maps to 256 entries. Native calls are
//! bounded separately. These controls do not enforce an OS process quota.
//! There is no module resolver, dynamic evaluation, filesystem or socket API.
//! Network operations belong to host-controlled workflow nodes.

mod helpers;
pub(super) mod message;
#[cfg(test)]
mod tests;

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rhai::packages::{ArithmeticPackage, BasicIteratorPackage, LogicPackage, Package};
use rhai::{Dynamic, Engine, EvalAltResult, Position, Scope};
use serde::{Deserialize, Serialize};

use crate::net::{ParsedRequest, ParsedResponse};

pub(super) type Native<T> = Result<T, Box<EvalAltResult>>;
pub(super) const MAX_SOURCE: usize = 64 * 1024;
pub(super) use helpers::{decode_url, encode_url, regex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptKind {
    Filter,
    Transform,
    Analyze,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Script {
    pub name: String,
    pub kind: ScriptKind,
    pub source: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptStore {
    pub scripts: Vec<Script>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub text: String,
    #[serde(default)]
    pub color: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScriptOutput {
    Filter(bool),
    Transformed,
    Notes(Vec<Note>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptResult {
    pub output: ScriptOutput,
    pub log: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptError {
    pub message: String,
    /// One-based, zero if the error is outside the source.
    pub line: usize,
    pub column: usize,
}

impl ScriptError {
    fn at(pos: Position, message: impl ToString) -> Self {
        Self {
            message: message.to_string(),
            line: pos.line().unwrap_or_default(),
            column: pos.position().unwrap_or_default(),
        }
    }

    pub(super) fn host(message: impl ToString) -> Self {
        Self::at(Position::NONE, message)
    }
}

impl fmt::Display for ScriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ScriptError {}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub operations: u64,
    pub timeout: Duration,
    /// Upper bound per string, message, helper result and accumulated log.
    pub bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            operations: 50_000,
            timeout: Duration::from_millis(250),
            bytes: 256 * 1024,
        }
    }
}

pub(super) struct Sandbox {
    pub engine: Engine,
    log: Arc<Mutex<Vec<String>>>,
    limits: Limits,
}

impl Sandbox {
    pub fn new(mut limits: Limits) -> Self {
        // Zero turns Rhai limits off. Never allow that, even for host-supplied settings.
        limits.bytes = limits.bytes.clamp(1, 1024 * 1024);
        let mut engine = Engine::new_raw();
        engine
            .register_global_module(ArithmeticPackage::new().as_shared_module())
            .register_global_module(LogicPackage::new().as_shared_module())
            .register_global_module(BasicIteratorPackage::new().as_shared_module())
            .disable_symbol("eval")
            .set_optimization_level(rhai::OptimizationLevel::None)
            .set_max_operations(limits.operations.max(1))
            .set_max_expr_depths(32, 16)
            .set_max_call_levels(12)
            .set_max_functions(32)
            .set_max_variables(64)
            .set_max_map_size(256)
            .set_max_array_size(limits.bytes.min(4096))
            .set_max_string_size(limits.bytes);
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = log.clone();
        engine.register_fn("log", move |line: &str| -> Native<()> {
            let mut lines = sink.lock().unwrap();
            if lines.len() >= 128
                || lines.iter().map(String::len).sum::<usize>() + line.len() > limits.bytes
            {
                return Err("log limit exceeded".into());
            }
            lines.push(line.to_owned());
            Ok(())
        });
        helpers::register(&mut engine, limits.bytes, limits.timeout);
        message::register(&mut engine);
        Self {
            engine,
            log,
            limits,
        }
    }

    fn compile(&self, source: &str) -> Result<rhai::AST, ScriptError> {
        if source.len() > MAX_SOURCE {
            return Err(ScriptError::host("script source too large"));
        }
        self.engine
            .compile(source)
            .map_err(|e| ScriptError::at(e.position(), e))
    }

    pub fn eval(
        mut self,
        source: &str,
        scope: &mut Scope<'_>,
    ) -> Result<(Dynamic, Vec<String>), ScriptError> {
        let start = Instant::now();
        let timeout = self.limits.timeout;
        let ast = self.compile(source)?;
        self.engine
            .on_progress(move |_| (start.elapsed() >= timeout).then(|| "timeout".into()));
        let result = self.engine.eval_ast_with_scope::<Dynamic>(scope, &ast);
        if start.elapsed() >= timeout {
            let pos = result
                .as_ref()
                .err()
                .map_or(Position::NONE, |e| e.position());
            return Err(ScriptError::at(pos, "script timed out"));
        }
        let value = result.map_err(|e| ScriptError::at(e.position(), e))?;
        let log = std::mem::take(&mut *self.log.lock().unwrap());
        Ok((value, log))
    }
}

pub fn validate(source: &str) -> Result<(), ScriptError> {
    Sandbox::new(Limits::default()).compile(source).map(drop)
}

impl Script {
    pub fn run(
        &self,
        request: Option<&mut ParsedRequest>,
        response: Option<&mut ParsedResponse>,
        limits: Limits,
    ) -> Result<ScriptResult, ScriptError> {
        self.run_in(request, response, Sandbox::new(limits))
    }

    pub(super) fn run_in(
        &self,
        request: Option<&mut ParsedRequest>,
        response: Option<&mut ParsedResponse>,
        sandbox: Sandbox,
    ) -> Result<ScriptResult, ScriptError> {
        if !self.enabled {
            return Err(ScriptError::host("script disabled"));
        }
        let mut scope = Scope::new();
        let messages = message::bind(
            &mut scope,
            request.as_deref(),
            response.as_deref(),
            sandbox.limits.bytes,
        )?;
        let (value, log) = sandbox.eval(&self.source, &mut scope)?;
        let output = match self.kind {
            ScriptKind::Filter => ScriptOutput::Filter(
                value
                    .as_bool()
                    .map_err(|_| ScriptError::host("filter must return bool"))?,
            ),
            ScriptKind::Analyze => {
                let notes: Vec<Note> =
                    rhai::serde::from_dynamic(&value).map_err(ScriptError::host)?;
                if notes.len() > 256 || notes.iter().any(|n| n.text.trim().is_empty()) {
                    return Err(ScriptError::host("expected up to 256 nonempty notes"));
                }
                ScriptOutput::Notes(notes)
            }
            ScriptKind::Transform => {
                messages.commit(request, response);
                ScriptOutput::Transformed
            }
        };
        Ok(ScriptResult { output, log })
    }
}
