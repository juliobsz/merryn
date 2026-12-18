//! Proxy settings: serde types persisted in the project's tool store and
//! compiled into an immutable snapshot that new connections read.
//!
//! Changing settings never disturbs connections already in flight: each
//! connection (and each outbound send) takes the snapshot current when it
//! starts.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::dialer::Dialer;
use super::tls::UpstreamTls;

/// Tool-store collection and document holding the project's proxy settings.
pub const SETTINGS_COLLECTION: &str = "proxy.settings";
pub const SETTINGS_DOCUMENT: &str = "current";

/// Default upstream TCP connect timeout.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Everything that shapes how the engine reaches upstreams.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxySettings {
    /// Listeners the UI offers to start (and may auto-start).
    pub listeners: Vec<ListenerSpec>,
    /// Host patterns whose `CONNECT` tunnels pass through without TLS
    /// interception (and without storing content).
    pub pass_through: Vec<String>,
    pub upstream_proxy: Option<UpstreamProxy>,
    pub dns_overrides: Vec<DnsOverride>,
    pub client_certificates: Vec<ClientCertificate>,
    pub tls: TlsOptions,
}

/// One listener configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ListenerSpec {
    pub bind: SocketAddr,
    /// Required for binds that are not loopback.
    pub allow_remote: bool,
    /// Serve non-proxy-aware clients: plain HTTP routed by `Host`, TLS routed
    /// by SNI (to port 443).
    pub invisible: bool,
    /// Upstream port invisible TLS clients are routed to.
    pub invisible_tls_port: u16,
    /// Start this listener when the project opens.
    pub auto_start: bool,
}

impl Default for ListenerSpec {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 8080)),
            allow_remote: false,
            invisible: false,
            invisible_tls_port: 443,
            auto_start: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamProxyKind {
    /// HTTP proxy reached with `CONNECT` for every upstream connection.
    Http,
    /// SOCKS5 proxy (host names are resolved by the proxy).
    Socks5,
}

/// Proxy every upstream connection goes through, except bypassed hosts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamProxy {
    pub kind: UpstreamProxyKind,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    /// Host patterns connected to directly.
    #[serde(default)]
    pub bypass: Vec<String>,
}

/// Resolve `host` (a host pattern) to `address`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsOverride {
    pub host: String,
    pub address: IpAddr,
}

/// mTLS identity presented to upstream hosts matching `host`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientCertificate {
    pub host: String,
    /// PEM certificate chain, leaf first.
    pub cert_pem: String,
    /// PEM private key (PKCS#8, PKCS#1 or SEC1).
    pub key_pem: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TlsOptions {
    /// Intercept `CONNECT` tunnels with leaves from the project CA (unless
    /// pass-through). Without a usable CA every tunnel passes through.
    pub intercept: bool,
    /// Trust the operating system's root store for upstream validation.
    pub trust_native_roots: bool,
    /// Extra PEM roots trusted for upstream validation.
    pub extra_roots_pem: Vec<String>,
    /// Accept invalid upstream certificates for proxied traffic, recording
    /// the failure category in the exchange's terminal reason.
    pub ignore_upstream_errors: bool,
}

impl Default for TlsOptions {
    fn default() -> Self {
        Self {
            intercept: true,
            trust_native_roots: true,
            extra_roots_pem: Vec::new(),
            ignore_upstream_errors: false,
        }
    }
}

/// Why settings were rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsError {
    pub field: String,
    pub reason: String,
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid proxy setting {}: {}", self.field, self.reason)
    }
}

impl std::error::Error for SettingsError {}

pub(crate) fn settings_error(field: impl Into<String>, reason: impl Into<String>) -> SettingsError {
    SettingsError {
        field: field.into(),
        reason: reason.into(),
    }
}

/// `example.test` (exact), `*.example.test` (any subdomain) or `*` (any
/// host). Case-insensitive; IPv6 literals may be bracketed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostPattern {
    kind: PatternKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PatternKind {
    Any,
    Exact(String),
    Suffix(String),
}

impl HostPattern {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim().trim_start_matches('[').trim_end_matches(']');
        if raw.is_empty() {
            return Err("empty host pattern".to_string());
        }
        let lower = raw.to_ascii_lowercase();
        if lower == "*" {
            return Ok(Self {
                kind: PatternKind::Any,
            });
        }
        if let Some(rest) = lower.strip_prefix("*.") {
            if rest.is_empty() || rest.contains('*') {
                return Err(format!("invalid wildcard pattern '{raw}'"));
            }
            return Ok(Self {
                kind: PatternKind::Suffix(format!(".{rest}")),
            });
        }
        if lower.contains('*') || lower.contains('/') || lower.contains(' ') {
            return Err(format!(
                "invalid host pattern '{raw}': use example.test, *.example.test or *"
            ));
        }
        Ok(Self {
            kind: PatternKind::Exact(lower),
        })
    }

    pub fn matches(&self, host: &str) -> bool {
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        match &self.kind {
            PatternKind::Any => true,
            PatternKind::Exact(h) => *h == host,
            PatternKind::Suffix(suffix) => host.ends_with(suffix.as_str()),
        }
    }
}

pub(crate) fn compile_patterns(
    field: &str,
    raw: &[String],
) -> Result<Vec<HostPattern>, SettingsError> {
    raw.iter()
        .map(|p| HostPattern::parse(p).map_err(|reason| settings_error(field, reason)))
        .collect()
}

/// Immutable compiled settings shared by connections that start while it
/// is current.
pub(crate) struct RuntimeConfig {
    pub(crate) settings: ProxySettings,
    pub(crate) pass_through: Vec<HostPattern>,
    pub(crate) dialer: Arc<Dialer>,
    /// Built on first TLS use: loading the OS root store can take a while.
    upstream_tls: OnceLock<Result<Arc<UpstreamTls>, String>>,
}

impl fmt::Debug for RuntimeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimeConfig")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl RuntimeConfig {
    /// Validates and compiles settings. TLS material is parsed here so
    /// invalid PEM is reported when the settings are applied.
    pub(crate) fn compile(settings: ProxySettings) -> Result<Self, SettingsError> {
        for (i, listener) in settings.listeners.iter().enumerate() {
            if !listener.bind.ip().is_loopback() && !listener.allow_remote {
                return Err(settings_error(
                    format!("listeners[{i}].bind"),
                    "a non-loopback bind needs allow_remote",
                ));
            }
        }
        let pass_through = compile_patterns("pass_through", &settings.pass_through)?;
        let dialer = Arc::new(Dialer::compile(&settings)?);
        // Validate TLS inputs eagerly (cheap without native roots).
        UpstreamTls::validate(&settings)?;
        Ok(Self {
            settings,
            pass_through,
            dialer,
            upstream_tls: OnceLock::new(),
        })
    }

    pub(crate) fn upstream_tls(&self) -> Result<Arc<UpstreamTls>, String> {
        self.upstream_tls
            .get_or_init(|| {
                UpstreamTls::build(&self.settings)
                    .map(Arc::new)
                    .map_err(|e| e.to_string())
            })
            .clone()
    }

    pub(crate) fn is_pass_through(&self, host: &str) -> bool {
        self.pass_through.iter().any(|p| p.matches(host))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_patterns_match_exact_wildcard_and_any() {
        let exact = HostPattern::parse("Example.TEST").unwrap();
        assert!(exact.matches("example.test"));
        assert!(exact.matches("EXAMPLE.test."));
        assert!(!exact.matches("a.example.test"));
        let wild = HostPattern::parse("*.example.test").unwrap();
        assert!(wild.matches("a.b.example.test"));
        assert!(!wild.matches("example.test"));
        assert!(HostPattern::parse("*").unwrap().matches("anything"));
        assert!(HostPattern::parse("[::1]").unwrap().matches("::1"));
        assert!(HostPattern::parse("a*b").is_err());
        assert!(HostPattern::parse("").is_err());
    }

    #[test]
    fn settings_round_trip_and_validation() {
        let settings = ProxySettings {
            pass_through: vec!["*.bank.test".into()],
            dns_overrides: vec![DnsOverride {
                host: "app.test".into(),
                address: "127.0.0.1".parse().unwrap(),
            }],
            ..ProxySettings::default()
        };
        let json = serde_json::to_string(&settings).unwrap();
        let back: ProxySettings = serde_json::from_str(&json).unwrap();
        assert_eq!(back, settings);
        let partial: ProxySettings = serde_json::from_str("{\"pass_through\":[\"x\"]}").unwrap();
        assert!(partial.tls.intercept && partial.tls.trust_native_roots);
        assert!(
            RuntimeConfig::compile(settings)
                .unwrap()
                .is_pass_through("www.bank.test")
        );
        let remote = ProxySettings {
            listeners: vec![ListenerSpec {
                bind: "0.0.0.0:8080".parse().unwrap(),
                ..ListenerSpec::default()
            }],
            ..ProxySettings::default()
        };
        assert!(RuntimeConfig::compile(remote).is_err());
    }
}
