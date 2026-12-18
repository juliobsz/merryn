//! Upstream TCP dialing: DNS overrides, then an optional HTTP (`CONNECT`) or
//! SOCKS5 upstream proxy. Every upstream socket the engine opens (proxied
//! exchanges, tunnels and outbound sends) comes from [`Dialer::connect`].

use std::io;
use std::net::IpAddr;
use std::time::Duration;

use base64::Engine as _;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

use super::settings::{
    DEFAULT_CONNECT_TIMEOUT, HostPattern, ProxySettings, SettingsError, UpstreamProxy,
    UpstreamProxyKind, compile_patterns, settings_error,
};

/// Largest proxy `CONNECT` response head accepted.
const MAX_PROXY_RESPONSE_HEAD: usize = 16 * 1024;

#[derive(Debug)]
pub(crate) struct Dialer {
    dns: Vec<(HostPattern, IpAddr)>,
    proxy: Option<CompiledProxy>,
    connect_timeout: Duration,
}

#[derive(Debug)]
struct CompiledProxy {
    spec: UpstreamProxy,
    bypass: Vec<HostPattern>,
}

impl Dialer {
    pub(crate) fn compile(settings: &ProxySettings) -> Result<Self, SettingsError> {
        let mut dns = Vec::new();
        for (i, entry) in settings.dns_overrides.iter().enumerate() {
            let pattern = HostPattern::parse(&entry.host)
                .map_err(|reason| settings_error(format!("dns_overrides[{i}].host"), reason))?;
            dns.push((pattern, entry.address));
        }
        let proxy = match &settings.upstream_proxy {
            None => None,
            Some(spec) => {
                if spec.host.trim().is_empty() || spec.port == 0 {
                    return Err(settings_error(
                        "upstream_proxy",
                        "needs a host and a non-zero port",
                    ));
                }
                if spec.password.is_some() && spec.username.is_none() {
                    return Err(settings_error(
                        "upstream_proxy.username",
                        "a password needs a username",
                    ));
                }
                Some(CompiledProxy {
                    bypass: compile_patterns("upstream_proxy.bypass", &spec.bypass)?,
                    spec: spec.clone(),
                })
            }
        };
        Ok(Self {
            dns,
            proxy,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        })
    }

    /// The address `host` resolves to under the DNS overrides, if any.
    pub(crate) fn override_for(&self, host: &str) -> Option<IpAddr> {
        self.dns
            .iter()
            .find(|(pattern, _)| pattern.matches(host))
            .map(|(_, ip)| *ip)
    }

    fn proxy_for(&self, host: &str) -> Option<&UpstreamProxy> {
        let proxy = self.proxy.as_ref()?;
        if proxy.bypass.iter().any(|p| p.matches(host)) {
            return None;
        }
        Some(&proxy.spec)
    }

    /// Opens a TCP connection to `host:port` (DNS name or IP literal, with or
    /// without brackets), bounded by the connect timeout.
    pub(crate) async fn connect(&self, host: &str, port: u16) -> io::Result<TcpStream> {
        match tokio::time::timeout(self.connect_timeout, self.connect_inner(host, port)).await {
            Ok(result) => result,
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("timed out connecting to {host}:{port}"),
            )),
        }
    }

    async fn connect_inner(&self, host: &str, port: u16) -> io::Result<TcpStream> {
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        let target_ip = self.override_for(bare);
        let stream = match self.proxy_for(bare) {
            None => match target_ip {
                Some(ip) => TcpStream::connect((ip, port)).await?,
                None => TcpStream::connect((bare, port)).await?,
            },
            Some(proxy) => {
                let target_host = match target_ip {
                    Some(ip) => ip.to_string(),
                    None => bare.to_string(),
                };
                match proxy.kind {
                    UpstreamProxyKind::Http => http_connect(proxy, &target_host, port).await?,
                    UpstreamProxyKind::Socks5 => socks5_connect(proxy, &target_host, port).await?,
                }
            }
        };
        let _ = stream.set_nodelay(true);
        Ok(stream)
    }
}

fn authority(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Opens a tunnel through an HTTP proxy with `CONNECT`.
async fn http_connect(proxy: &UpstreamProxy, host: &str, port: u16) -> io::Result<TcpStream> {
    let mut stream = TcpStream::connect((proxy.host.as_str(), proxy.port)).await?;
    let target = authority(host, port);
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some(user) = &proxy.username {
        let credentials = format!("{user}:{}", proxy.password.as_deref().unwrap_or(""));
        let encoded = base64::engine::general_purpose::STANDARD.encode(credentials);
        request.push_str(&format!("Proxy-Authorization: Basic {encoded}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;
    // Read the response head byte by byte so no tunneled byte is consumed.
    let mut head = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= MAX_PROXY_RESPONSE_HEAD {
            return Err(io::Error::other("upstream proxy response head too large"));
        }
        if stream.read(&mut byte).await? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "upstream proxy closed the connection during CONNECT",
            ));
        }
        head.push(byte[0]);
    }
    let status_line = head
        .split(|b| *b == b'\n')
        .next()
        .map(|l| String::from_utf8_lossy(l).trim().to_string())
        .unwrap_or_default();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok());
    match status {
        Some(code) if (200..300).contains(&code) => Ok(stream),
        Some(407) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "upstream proxy requires authentication (407)",
        )),
        _ => Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("upstream proxy refused CONNECT {target}: {status_line}"),
        )),
    }
}

/// Opens a connection through a SOCKS5 proxy; host names are resolved by the
/// proxy.
async fn socks5_connect(proxy: &UpstreamProxy, host: &str, port: u16) -> io::Result<TcpStream> {
    let proxy_addr = (proxy.host.as_str(), proxy.port);
    let target = (host, port);
    let result = match &proxy.username {
        Some(user) => {
            tokio_socks::tcp::Socks5Stream::connect_with_password(
                proxy_addr,
                target,
                user,
                proxy.password.as_deref().unwrap_or(""),
            )
            .await
        }
        None => tokio_socks::tcp::Socks5Stream::connect(proxy_addr, target).await,
    };
    match result {
        Ok(stream) => Ok(stream.into_inner()),
        Err(tokio_socks::Error::Io(err)) => Err(err),
        Err(err) => Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("SOCKS5 proxy error: {err}"),
        )),
    }
}
