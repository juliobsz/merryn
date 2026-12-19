use std::io::{self, BufRead, Read, Write};

use serde_json::{Value, json};
use workbench_core::assistant::{Tools, definitions};

use crate::{MAX_REQUEST, Result};

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

/// Stateless MCP over both transports. A notification never executes a tool.
pub async fn rpc(tools: &Tools, input: &[u8]) -> Option<Value> {
    let Ok(req) = serde_json::from_slice::<Value>(input) else {
        return Some(error(&Value::Null, -32700, "Parse error"));
    };
    let id = &req["id"];
    if req["jsonrpc"] != "2.0"
        || !req["method"].is_string()
        || !(id.is_null() || id.is_string() || id.is_number())
    {
        return Some(error(&Value::Null, -32600, "Invalid request"));
    }
    req.get("id")?;
    let params = &req["params"];
    if !params.is_null() && !params.is_object() {
        return Some(error(id, -32602, "Expected object params"));
    }
    let result = match req["method"].as_str()? {
        "initialize" => {
            let versions = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
            let version = params["protocolVersion"]
                .as_str()
                .filter(|v| versions.contains(v))
                .unwrap_or("2025-11-25");
            json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":env!("CARGO_PKG_NAME"),"version":env!("CARGO_PKG_VERSION")}})
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools":definitions()}),
        "tools/call" => {
            let Some(name) = params["name"].as_str() else {
                return Some(error(id, -32602, "Missing tool name"));
            };
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            if !args.is_object() || !definitions().iter().any(|d| d["name"] == name) {
                return Some(error(id, -32602, "Invalid tool name or arguments"));
            }
            let result = tools.call_headless(name, args).await;
            let failed = result.is_err();
            let text = result.unwrap_or_else(|e| e);
            json!({"content":[{"type":"text","text":text}],"isError":failed})
        }
        _ => return Some(error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

pub async fn stdio(tools: &Tools) -> Result<()> {
    // A blocked stdin read must not hold up Tokio runtime shutdown on SIGTERM.
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    std::thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        loop {
            let mut line = Vec::new();
            let read = stdin
                .by_ref()
                .take(MAX_REQUEST as u64 + 1)
                .read_until(b'\n', &mut line);
            match read {
                Ok(0) => break,
                Ok(n) if n > MAX_REQUEST => {
                    let _ = tx.blocking_send(Err(io::Error::other("MCP line too long")));
                    break;
                }
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    break;
                }
                _ => {
                    if tx.blocking_send(Ok(line)).is_err() {
                        break;
                    }
                }
            }
        }
    });
    while let Some(line) = rx.recv().await {
        if let Some(reply) = rpc(tools, &line?).await {
            let mut out = io::stdout().lock();
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
    }
    Ok(())
}
