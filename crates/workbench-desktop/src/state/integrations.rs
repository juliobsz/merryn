//! The local REST API and MCP over HTTP, served in-process for the open
//! project by `workbench_server::api`.
//!
//! The server binds a loopback address only (`SettingsData::api.bind`),
//! authenticates every request with a bearer token kept in the OS
//! credential store, and applies the assistant's tool permissions to MCP
//! tool calls. It stops when the project closes. A watch channel rotates
//! the token for all requests, including on existing connections.

use std::net::SocketAddr;

use gpui_kit::*;
use serde_json::json;
use tokio::sync::{oneshot, watch};

use super::{AppState, ToastLevel};

/// Credential store reference of the API bearer token.
pub(crate) const TOKEN_REFERENCE: &str = "workbench.api.token";

/// A running server.
pub(crate) struct RunningApi {
    pub(crate) addr: SocketAddr,
    /// Dropping the sender stops the server.
    _stop: oneshot::Sender<()>,
    token: watch::Sender<String>,
}

#[derive(Default)]
pub(crate) struct IntegrationsState {
    pub(crate) running: Option<RunningApi>,
    pub(crate) starting: bool,
    pub(crate) error: Option<String>,
    /// The token while the user chose to show it.
    pub(crate) revealed_token: Option<String>,
}

impl IntegrationsState {
    pub(crate) fn addr(&self) -> Option<SocketAddr> {
        self.running.as_ref().map(|r| r.addr)
    }
}

/// MCP client configuration for a server at `addr`.
pub(crate) fn mcp_config(addr: SocketAddr, token: &str) -> String {
    let config = json!({
        "mcpServers": {
            "workbench": {
                "type": "http",
                "url": format!("http://{addr}/mcp"),
                "headers": {"Authorization": format!("Bearer {token}")}
            }
        }
    });
    serde_json::to_string_pretty(&config).unwrap_or_default()
}

/// A `curl` command checking the API.
pub(crate) fn curl_example(addr: SocketAddr, token: &str) -> String {
    format!("curl -H 'Authorization: Bearer {token}' http://{addr}/project")
}

/// The masked form of a token for display.
pub(crate) const MASKED_TOKEN: &str = "••••••••••••••••";

impl AppState {
    /// Stops the server (a project job is starting).
    pub(crate) fn reset_integrations(&mut self) {
        self.integrations = Default::default();
    }

    /// The bearer token, created on first use.
    pub(crate) fn api_token(&mut self) -> Result<String, String> {
        let store = self.core.credential_store().clone();
        match store.get(TOKEN_REFERENCE) {
            Ok(token) => {
                return String::from_utf8(token.to_vec())
                    .ok()
                    .filter(|t| t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit()))
                    .ok_or_else(|| "Invalid stored token. Regenerate it to continue.".into());
            }
            Err(e) if e.kind == workbench_core::CredentialStoreErrorKind::NotFound => {}
            Err(e) => return Err(format!("Could not read the API token: {e}")),
        }
        let token = workbench_server::new_token();
        store
            .put(TOKEN_REFERENCE, token.as_bytes())
            .map_err(|e| format!("Could not store the API token: {e}"))?;
        Ok(token)
    }

    pub fn set_api_bind(&mut self, bind: &str, cx: &mut Context<Self>) {
        self.settings.data.api.bind = bind.trim().to_string();
        self.settings.save();
        cx.notify();
    }

    /// Starts the API on the configured loopback address.
    pub fn start_api(&mut self, cx: &mut Context<Self>) {
        if self.integrations.running.is_some() || self.integrations.starting {
            return;
        }
        let bind = match self.settings.data.api.bind.parse::<SocketAddr>() {
            Ok(addr) if addr.ip().is_loopback() => addr,
            Ok(_) => {
                return self.api_failed(
                    "The desktop serves the API on loopback addresses only.".into(),
                    cx,
                );
            }
            Err(_) => {
                return self.api_failed("Enter an address such as 127.0.0.1:8090.".into(), cx);
            }
        };
        let Some(engine) = self.engine() else {
            return self.api_failed("Open a project to serve it over the API.".into(), cx);
        };
        let token = match self.api_token() {
            Ok(token) => token,
            Err(err) => return self.api_failed(err, cx),
        };
        let Some(tools) = self.assistant_tools() else {
            return self.api_failed("The project tools are unavailable.".into(), cx);
        };
        let (token_tx, token) = watch::channel(token);
        self.integrations.starting = true;
        self.integrations.error = None;
        cx.notify();
        let (ready_tx, ready_rx) = oneshot::channel::<Result<SocketAddr, String>>();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        super::automation::runtime().spawn(async move {
            let socket = match tokio::net::TcpListener::bind(bind).await {
                Ok(socket) => socket,
                Err(err) => {
                    let _ = ready_tx.send(Err(format!("Could not listen on {bind}: {err}")));
                    return;
                }
            };
            let _ = ready_tx.send(socket.local_addr().map_err(|e| e.to_string()));
            let shutdown = async move {
                let _ = stop_rx.await;
                Ok(())
            };
            let _ =
                workbench_server::api::serve(socket, engine, tools, token, false, shutdown).await;
        });
        let epoch = self.project_epoch;
        cx.spawn(async move |this, cx| {
            let ready = ready_rx
                .await
                .unwrap_or_else(|_| Err("The server stopped while starting.".into()));
            this.update(cx, |this, cx| {
                if this.project_epoch != epoch {
                    return;
                }
                this.integrations.starting = false;
                match ready {
                    Ok(addr) => {
                        this.integrations.running = Some(RunningApi {
                            addr,
                            _stop: stop_tx,
                            token: token_tx,
                        });
                        this.toast(
                            ToastLevel::Success,
                            format!("API and MCP listening on http://{addr}"),
                            cx,
                        );
                    }
                    Err(err) => this.api_failed(err, cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn api_failed(&mut self, err: String, cx: &mut Context<Self>) {
        self.integrations.error = Some(err.clone());
        self.toast(ToastLevel::Error, err, cx);
    }

    pub fn stop_api(&mut self, cx: &mut Context<Self>) {
        if self.integrations.running.take().is_some() {
            self.toast(ToastLevel::Info, "API and MCP server stopped.", cx);
        }
        cx.notify();
    }

    /// Replaces the token without releasing the listening socket.
    pub fn regenerate_api_token(&mut self, cx: &mut Context<Self>) {
        let token = workbench_server::new_token();
        if let Err(err) = self
            .core
            .credential_store()
            .put(TOKEN_REFERENCE, token.as_bytes())
        {
            return self.api_failed(format!("Could not store the API token: {err}"), cx);
        }
        if let Some(api) = &self.integrations.running {
            api.token.send_replace(token.clone());
        }
        if self.integrations.revealed_token.is_some() {
            self.integrations.revealed_token = Some(token);
        }
        self.integrations.error = None;
        self.toast(
            ToastLevel::Success,
            "New API token created. The previous token no longer works.",
            cx,
        );

        cx.notify();
    }

    pub fn toggle_api_token(&mut self, cx: &mut Context<Self>) {
        self.integrations.revealed_token = match self.integrations.revealed_token {
            Some(_) => None,
            None => match self.api_token() {
                Ok(token) => Some(token),
                Err(err) => {
                    self.api_failed(err, cx);
                    None
                }
            },
        };
        cx.notify();
    }

    /// Copies the token, or the MCP config or curl example that uses it.
    pub fn copy_api_text(&mut self, what: ApiCopy, cx: &mut Context<Self>) {
        let token = match self.api_token() {
            Ok(token) => token,
            Err(err) => return self.api_failed(err, cx),
        };
        let addr = self
            .integrations
            .addr()
            .or_else(|| self.settings.data.api.bind.parse().ok())
            .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 8090)));
        let (text, label) = match what {
            ApiCopy::Token => (token, "the API token"),
            ApiCopy::McpConfig => (mcp_config(addr, &token), "the MCP client config"),
            ApiCopy::Curl => (curl_example(addr, &token), "the curl example"),
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.toast(ToastLevel::Info, format!("Copied {label}."), cx);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiCopy {
    Token,
    McpConfig,
    Curl,
}

#[cfg(test)]
mod tests {
    use super::mcp_config;

    #[test]
    fn mcp_config_points_at_the_mcp_route() {
        let text = mcp_config("127.0.0.1:8090".parse().unwrap(), "abc");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        let server = &value["mcpServers"]["workbench"];
        assert_eq!(server["url"], "http://127.0.0.1:8090/mcp");
        assert_eq!(server["headers"]["Authorization"], "Bearer abc");
    }
}
