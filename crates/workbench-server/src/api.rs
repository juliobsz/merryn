use std::{convert::Infallible, sync::Arc, time::Duration};

use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, sync::watch, task::JoinSet, time::timeout};
use workbench_core::{
    CaptureConfig, EngineHandle, ListenerInfo, ProxySettings, StopCause, assistant::Tools,
    engine::ListenerSpec,
};

use crate::{MAX_REQUEST, Result, check_bind, mcp};

struct Api {
    engine: EngineHandle,
    tools: Tools,
    token: watch::Receiver<String>,
    remote: bool,
}

/// Serves the REST API and MCP over HTTP on `socket` until `shutdown`
/// resolves, then drains open connections for up to five seconds.
pub async fn serve(
    socket: TcpListener,
    engine: EngineHandle,
    tools: Tools,
    token: watch::Receiver<String>,
    remote: bool,
    shutdown: impl std::future::Future<Output = std::io::Result<()>>,
) -> Result<()> {
    check_bind(socket.local_addr()?, remote)?;
    let api = Arc::new(Api {
        engine,
        tools,
        token,
        remote,
    });
    let (closing, _) = watch::channel(false);
    let mut connections = JoinSet::new();
    let signal = shutdown;
    tokio::pin!(signal);
    loop {
        tokio::select! {
            result = &mut signal => {
                result?;
                break;
            }
            Some(_) = connections.join_next() => {}
            result = socket.accept(), if connections.len() < 64 => {
                let (stream, _) = result?;
                let api = api.clone();
                let mut close = closing.subscribe();
                connections.spawn(async move {
                    let service = service_fn(move |req| handle(api.clone(), req));
                    let conn = http1::Builder::new()
                        .timer(TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(10))
                        .serve_connection(TokioIo::new(stream), service);
                    tokio::pin!(conn);
                    tokio::select! {
                        _ = &mut conn => {}
                        _ = close.changed() => {
                            conn.as_mut().graceful_shutdown();
                            let _ = conn.await;
                        }
                    }
                });
            }
        }
    }
    closing.send_replace(true);
    let _ = timeout(Duration::from_secs(5), async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    Ok(())
}

type Reply = Response<Full<Bytes>>;
fn reply(status: StatusCode, value: Value) -> Reply {
    let bytes = if status == StatusCode::ACCEPTED {
        Vec::new()
    } else {
        value.to_string().into_bytes()
    };
    let mut response = Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header("cache-control", "no-store");
    if status == StatusCode::UNAUTHORIZED {
        response = response.header("www-authenticate", "Bearer");
    }
    response.body(Full::new(bytes.into())).unwrap()
}

async fn handle(api: Arc<Api>, req: Request<Incoming>) -> std::result::Result<Reply, Infallible> {
    let auth = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split_once(' '));
    if !auth.is_some_and(|(scheme, token)| {
        scheme.eq_ignore_ascii_case("bearer")
            && bool::from(token.as_bytes().ct_eq(api.token.borrow().as_bytes()))
    }) {
        return Ok(reply(
            StatusCode::UNAUTHORIZED,
            json!({"error":"bearer token required"}),
        ));
    }
    if req.headers().contains_key("origin") {
        return Ok(reply(
            StatusCode::FORBIDDEN,
            json!({"error":"browser origins are not accepted"}),
        ));
    }
    let (parts, body) = req.into_parts();
    let input = match timeout(
        Duration::from_secs(15),
        Limited::new(body, MAX_REQUEST).collect(),
    )
    .await
    {
        Ok(Ok(bytes)) => bytes.to_bytes(),
        Ok(Err(_)) => {
            return Ok(reply(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({"error":"request body limit is 1 MiB"}),
            ));
        }
        Err(_) => {
            return Ok(reply(
                StatusCode::REQUEST_TIMEOUT,
                json!({"error":"request body timeout"}),
            ));
        }
    };
    let path = parts.uri.path();
    if path == "/mcp" {
        if parts.method != "POST" {
            return Ok(reply(
                StatusCode::METHOD_NOT_ALLOWED,
                json!({"error":"use POST"}),
            ));
        }
        return Ok(match mcp::rpc(&api.tools, &input).await {
            Some(result) => reply(StatusCode::OK, result),
            None => reply(StatusCode::ACCEPTED, Value::Null),
        });
    }
    let result = api
        .route(
            parts.method.as_str(),
            path,
            parts.uri.query().unwrap_or_default(),
            &input,
        )
        .await;
    Ok(match result {
        Ok(Some(value)) => reply(StatusCode::OK, value),
        Ok(None) => reply(StatusCode::NOT_FOUND, json!({"error":"not found"})),
        Err(e) => reply(StatusCode::BAD_REQUEST, json!({"error":e.to_string()})),
    })
}

fn listener(info: &ListenerInfo) -> Value {
    json!({"id":info.listener_id,"bind":info.bind_addr,"invisible":info.invisible,"failed":info.failed})
}

fn params(query: &str) -> Result<Value> {
    let mut args = json!({});
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        args[&*k] = match &*k {
            "limit" | "offset" | "before" => json!(v.parse::<u64>()?),
            "regex" => json!(v.parse::<bool>()?),
            _ => json!(v),
        };
    }
    Ok(args)
}

impl Api {
    async fn route(
        &self,
        method: &str,
        path: &str,
        query: &str,
        input: &[u8],
    ) -> Result<Option<Value>> {
        let engine = &self.engine;
        let output = match (method, path) {
            ("GET", "/health" | "/version") => {
                json!({"ok":!engine.storage_failed() && !engine.is_stopped(),"version":env!("CARGO_PKG_VERSION")})
            }
            ("GET", "/project") => {
                let info = engine.project_info();
                json!({"id":info.id.as_str(),"name":info.display_name(),"format_version":info.format_version,"created_at_ms":info.created_at_ms})
            }
            ("GET", "/settings") => json!(engine.settings()),
            ("PUT", "/settings") => {
                let settings: ProxySettings = serde_json::from_slice(input)?;
                for spec in &settings.listeners {
                    check_bind(spec.bind, self.remote)?;
                }
                let engine = engine.clone();
                tokio::task::spawn_blocking(move || engine.set_settings(settings)).await??;
                json!({"ok":true})
            }
            ("GET", "/listeners") => {
                json!(engine.listeners().iter().map(listener).collect::<Vec<_>>())
            }
            ("POST", "/listeners") => {
                let mut spec: ListenerSpec = serde_json::from_slice(input)?;
                check_bind(spec.bind, self.remote)?;
                spec.allow_remote = self.remote;
                listener(
                    &engine
                        .start_listener(CaptureConfig::from_spec(&spec))
                        .await??,
                )
            }
            ("DELETE", p) if p.starts_with("/listeners/") => {
                let id = p["/listeners/".len()..].parse()?;
                if engine.stop_listener(id, StopCause::Stop).await?.is_none() {
                    return Ok(None);
                }
                json!({"stopped":id})
            }
            _ => {
                let (name, args) = match (method, path) {
                    ("GET", "/exchanges") => ("list_exchanges", params(query)?),
                    ("GET", p) if p.starts_with("/exchanges/") => (
                        "get_exchange",
                        json!({"id":p["/exchanges/".len()..].parse::<i64>()?}),
                    ),
                    ("GET", "/search") => ("search", params(query)?),
                    ("GET", "/sitemap") => ("sitemap", params(query)?),
                    ("GET", "/findings") => ("list_findings", params(query)?),
                    ("POST", "/send") => ("send_request", serde_json::from_slice(input)?),
                    ("POST", "/passive-scan") => {
                        ("run_passive_scan", serde_json::from_slice(input)?)
                    }
                    _ => return Ok(None),
                };
                self.tools.call_trusted(name, args).await?
            }
        };
        Ok(Some(output))
    }
}
