use std::{
    net::IpAddr,
    sync::{Arc, OnceLock},
    time::Duration,
};

use bytes::Bytes;
use http::{HeaderValue, Request};
use http_body_util::{BodyExt, Full, Limited};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rustls::{ClientConfig, RootCertStore, pki_types::ServerName};
use serde_json::Value;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::TlsConnector;
use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Anthropic,
    OpenAi,
}

/// A full provider endpoint. Contains no credentials. Plain HTTP is restricted
/// to literal loopback addresses for local providers.
#[derive(Clone, Debug)]
pub struct Provider {
    pub protocol: Protocol,
    pub endpoint: Url,
    pub model: String,
}

impl Default for Provider {
    fn default() -> Self {
        Self {
            protocol: Protocol::Anthropic,
            endpoint: Url::parse("https://api.anthropic.com/v1/messages").unwrap(),
            model: "claude-opus-5-5".into(),
        }
    }
}

impl Provider {
    pub fn openai(endpoint: Url, model: impl Into<String>) -> Self {
        Self {
            protocol: Protocol::OpenAi,
            endpoint,
            model: model.into(),
        }
    }

    pub(super) async fn post(&self, key: &str, body: String) -> Result<Value, String> {
        timeout(Duration::from_secs(90), self.request(key, body))
            .await
            .map_err(|_| "provider timed out")?
    }

    async fn request(&self, key: &str, body: String) -> Result<Value, String> {
        let url = &self.endpoint;
        let host = url
            .host_str()
            .ok_or("provider host is required")?
            .trim_matches(['[', ']']);
        let port = url.port_or_known_default().ok_or("missing provider port")?;
        if !(url.scheme() == "https"
            || url.scheme() == "http" && host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()))
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err("use HTTPS or loopback HTTP without URL credentials or fragments".into());
        }
        let mut req = Request::post(&url[url::Position::BeforePath..])
            .header(
                "host",
                &url[url::Position::BeforeHost..url::Position::AfterPort],
            )
            .header("content-type", "application/json")
            .header("connection", "close");
        if key.is_empty() {
            return Err("missing API key".into());
        }
        let (header, secret) = match self.protocol {
            Protocol::Anthropic => {
                req = req.header("anthropic-version", "2023-06-01");
                ("x-api-key", HeaderValue::from_str(key))
            }
            Protocol::OpenAi => (
                "authorization",
                HeaderValue::from_str(&format!("Bearer {key}")),
            ),
        };
        let mut secret = secret.map_err(|_| "invalid API key")?;
        secret.set_sensitive(true);
        let req = req
            .header(header, secret)
            .body(Full::new(Bytes::from(body)))
            .map_err(|_| "invalid provider request")?;
        let socket = TcpStream::connect((host, port))
            .await
            .map_err(|e| e.to_string())?;
        if url.scheme() == "http" {
            return send(socket, req).await;
        }
        // Deliberately independent of the project's dialer, CA, hooks and history.
        let config = tokio::task::spawn_blocking(tls_config)
            .await
            .map_err(|e| e.to_string())?;
        let name = ServerName::try_from(host.to_owned()).map_err(|_| "invalid provider host")?;
        let tls = TlsConnector::from(config)
            .connect(name, socket)
            .await
            .map_err(|e| e.to_string())?;
        send(tls, req).await
    }
}

async fn send(
    io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    req: Request<Full<Bytes>>,
) -> Result<Value, String> {
    let (mut client, connection) = http1::handshake(TokioIo::new(io))
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(connection);
    let response = client.send_request(req).await.map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        // Never echo provider error bodies (which may contain credentials).
        return Err(format!("provider returned {}", response.status()));
    }
    let bytes = Limited::new(response.into_body(), 1024 * 1024)
        .collect()
        .await
        .map_err(|e| e.to_string())?
        .to_bytes();
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

fn tls_config() -> Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = RootCertStore::empty();
            roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
            Arc::new(
                ClientConfig::builder_with_provider(crate::trust::leaf::ring_provider())
                    .with_safe_default_protocol_versions()
                    .expect("ring supports TLS")
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            )
        })
        .clone()
}
