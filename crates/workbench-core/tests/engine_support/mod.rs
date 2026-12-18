//! Shared helpers for the engine integration tests: a project with a CA,
//! a test PKI, keep-alive HTTP(S) origins that log what they receive, proxy
//! clients and tiny upstream HTTP and SOCKS5 proxies.

#![allow(dead_code)]

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection};
use workbench_core::{
    ExchangeState, ExchangeSummary, ListOrder, MemoryCredentialStore, WorkbenchCore,
};

pub const IO_TIMEOUT: Duration = Duration::from_secs(10);

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "wb-engine-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[allow(deprecated)]
pub fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// A project with a ready CA in an in-memory credential store.
pub struct Env {
    pub dir: TempDir,
    pub core: WorkbenchCore,
    pub project_ca: CertificateDer<'static>,
}

impl Env {
    pub fn new(tag: &str) -> Self {
        let dir = TempDir::new(tag);
        let store = Arc::new(MemoryCredentialStore::new());
        let mut core = WorkbenchCore::with_credential_store(store);
        core.create_project(dir.0.join("engine.wbproj")).unwrap();
        let identity = core.create_project_ca().unwrap();
        Self {
            dir,
            core,
            project_ca: CertificateDer::from(identity.certificate_der),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.dir.0.join("engine.wbproj")
    }

    /// Every exchange, oldest first.
    pub fn rows(&self) -> Vec<ExchangeSummary> {
        self.core
            .open_reader()
            .unwrap()
            .list_exchanges(ListOrder::Ascending, None, None)
            .unwrap()
    }

    /// Waits until `n` exchanges exist and none is active.
    pub fn wait_settled(&self, n: usize) -> Vec<ExchangeSummary> {
        let deadline = Instant::now() + IO_TIMEOUT;
        loop {
            let rows = self.rows();
            if rows.len() == n && rows.iter().all(|r| r.state != ExchangeState::Active) {
                return rows;
            }
            assert!(Instant::now() < deadline, "did not settle: {rows:#?}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn body(&self, id: workbench_core::BodyId) -> Vec<u8> {
        self.core.read_body_range(id, 0, 1 << 20).unwrap().bytes
    }

    /// Every byte of the project files.
    pub fn project_bytes(&self) -> Vec<u8> {
        let mut all = Vec::new();
        for entry in std::fs::read_dir(&self.dir.0).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                all.extend(std::fs::read(path).unwrap_or_default());
            }
        }
        all
    }
}

pub fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// A test root that issues origin leaves.
pub struct Pki {
    pub der: CertificateDer<'static>,
    issuer: Issuer<'static, KeyPair>,
    pem: String,
}

impl Pki {
    pub fn new(name: &str) -> Self {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.distinguished_name.push(DnType::CommonName, name);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let cert = params.self_signed(&key).unwrap();
        Self {
            der: cert.der().clone(),
            pem: cert.pem(),
            issuer: Issuer::new(params, key),
        }
    }

    pub fn pem(&self) -> String {
        self.pem.clone()
    }

    pub fn leaf(&self, names: &[&str]) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
        let key = KeyPair::generate().unwrap();
        let mut params =
            CertificateParams::new(names.iter().map(|s| s.to_string()).collect::<Vec<_>>())
                .unwrap();
        params.distinguished_name.push(DnType::CommonName, names[0]);
        let cert = params.signed_by(&key, &self.issuer).unwrap();
        (
            vec![cert.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
    }

    /// PEM certificate and key for a client identity.
    pub fn client_identity(&self, name: &str) -> (String, String) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec![name.to_string()]).unwrap();
        params.distinguished_name.push(DnType::CommonName, name);
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
        let cert = params.signed_by(&key, &self.issuer).unwrap();
        (cert.pem(), key.serialize_pem())
    }
}

/// One request an origin received.
#[derive(Clone, Debug)]
pub struct Seen {
    pub head: String,
    pub body: Vec<u8>,
}

/// Keep-alive HTTP/1.1 origin (plain or TLS) answering `200` with
/// `echo:<path>`; `/slow` waits 600 ms first.
pub struct Origin {
    pub addr: SocketAddr,
    pub seen: Arc<Mutex<Vec<Seen>>>,
}

impl Origin {
    pub fn plain() -> Self {
        Self::spawn(None)
    }

    pub fn tls(chain: Vec<CertificateDer<'static>>, key: PrivateKeyDer<'static>) -> Self {
        Self::tls_with(chain, key, None)
    }

    /// TLS origin that requires a client certificate issued by `client_ca`.
    pub fn tls_with(
        chain: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
        client_ca: Option<&Pki>,
    ) -> Self {
        let builder = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap();
        let builder = match client_ca {
            Some(ca) => {
                let mut roots = RootCertStore::empty();
                roots.add(ca.der.clone()).unwrap();
                let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                    Arc::new(roots),
                    provider(),
                )
                .build()
                .unwrap();
                builder.with_client_cert_verifier(verifier)
            }
            None => builder.with_no_client_auth(),
        };
        let config = builder.with_single_cert(chain, key).unwrap();
        Self::spawn(Some(Arc::new(config)))
    }

    fn spawn(tls: Option<Arc<ServerConfig>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let log = Arc::clone(&log);
                let tls = tls.clone();
                thread::spawn(move || {
                    stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
                    match tls {
                        None => serve_http(stream, &log),
                        Some(config) => {
                            let mut tcp = stream;
                            let Ok(mut conn) = ServerConnection::new(config) else {
                                return;
                            };
                            while conn.is_handshaking() {
                                if conn.complete_io(&mut tcp).is_err() {
                                    return;
                                }
                            }
                            serve_http(rustls::StreamOwned::new(conn, tcp), &log);
                        }
                    }
                });
            }
        });
        Self { addr, seen }
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

fn serve_http(mut stream: impl Read + Write, log: &Mutex<Vec<Seen>>) {
    loop {
        let Ok(head) = read_head(&mut stream) else {
            return;
        };
        let len = header(&head, "content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0usize);
        let mut body = vec![0u8; len];
        if stream.read_exact(&mut body).is_err() {
            return;
        }
        let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
        log.lock().unwrap().push(Seen {
            head: head.clone(),
            body,
        });
        if path == "/slow" {
            thread::sleep(Duration::from_millis(600));
        }
        let reply = format!("echo:{path}");
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nX-Origin: test\r\nContent-Length: {}\r\n\r\n{reply}",
            reply.len()
        );
        let _ = stream.flush();
    }
}

pub fn read_head(stream: &mut impl Read) -> std::io::Result<String> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte)? == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        buf.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

pub fn header(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (n, v) = line.split_once(':')?;
        n.trim()
            .eq_ignore_ascii_case(name)
            .then(|| v.trim().to_string())
    })
}

/// A parsed response read from a stream.
#[derive(Debug)]
pub struct Reply {
    pub head: String,
    pub status: u16,
    pub body: Vec<u8>,
}

pub fn read_reply(stream: &mut impl Read) -> Reply {
    let head = read_head(stream).expect("response head");
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let len = header(&head, "content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0usize);
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).expect("response body");
    Reply { head, status, body }
}

pub fn connect(addr: SocketAddr) -> TcpStream {
    let stream = TcpStream::connect_timeout(&addr, IO_TIMEOUT).unwrap();
    stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    stream
}

/// Sends one request through an HTTP proxy listener.
pub fn proxy_request(listener: SocketAddr, raw: &str) -> Reply {
    let mut stream = connect(listener);
    stream.write_all(raw.as_bytes()).unwrap();
    read_reply(&mut stream)
}

pub type Tls = rustls::StreamOwned<ClientConnection, TcpStream>;

/// TLS over `tcp` trusting only `root`.
pub fn tls_client(
    tcp: TcpStream,
    root: &CertificateDer<'static>,
    name: &str,
) -> std::io::Result<Tls> {
    let mut roots = RootCertStore::empty();
    roots.add(root.clone()).unwrap();
    let mut config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let conn = ClientConnection::new(
        Arc::new(config),
        ServerName::try_from(name.to_string()).unwrap(),
    )
    .unwrap();
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    while tls.conn.is_handshaking() {
        tls.conn.complete_io(&mut tls.sock)?;
    }
    Ok(tls)
}

/// Opens a `CONNECT` tunnel and returns the socket after the `200`.
pub fn connect_tunnel(listener: SocketAddr, authority: &str) -> TcpStream {
    let mut tcp = connect(listener);
    write!(
        tcp,
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n"
    )
    .unwrap();
    let head = read_head(&mut tcp).unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    tcp
}

/// Relays bytes both ways until either side closes.
fn relay(a: TcpStream, b: TcpStream) {
    let (mut a2, mut b2) = (a.try_clone().unwrap(), b.try_clone().unwrap());
    let (mut a, mut b) = (a, b);
    let t = thread::spawn(move || {
        let _ = std::io::copy(&mut a2, &mut b2);
        let _ = b2.shutdown(std::net::Shutdown::Write);
    });
    let _ = std::io::copy(&mut b, &mut a);
    let _ = a.shutdown(std::net::Shutdown::Write);
    let _ = t.join();
}

/// Minimal upstream HTTP proxy: answers `CONNECT` and relays. Records every
/// `CONNECT` head it receives.
pub struct HttpProxy {
    pub addr: SocketAddr,
    pub heads: Arc<Mutex<Vec<String>>>,
}

impl HttpProxy {
    pub fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let heads = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&heads);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut client) = stream else { return };
                let log = Arc::clone(&log);
                thread::spawn(move || {
                    client.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
                    let Ok(head) = read_head(&mut client) else {
                        return;
                    };
                    log.lock().unwrap().push(head.clone());
                    let target = head.split_whitespace().nth(1).unwrap_or("").to_string();
                    let Ok(upstream) = TcpStream::connect(&target) else {
                        let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n");
                        return;
                    };
                    client
                        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                        .unwrap();
                    client.set_read_timeout(None).unwrap();
                    relay(client, upstream);
                });
            }
        });
        Self { addr, heads }
    }
}

/// Minimal SOCKS5 proxy (no authentication) that resolves the domain names
/// in `names` itself. Records every requested destination.
pub struct Socks5Proxy {
    pub addr: SocketAddr,
    pub requests: Arc<Mutex<Vec<String>>>,
}

impl Socks5Proxy {
    pub fn spawn(names: Vec<(String, SocketAddr)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut client) = stream else { return };
                let log = Arc::clone(&log);
                let names = names.clone();
                thread::spawn(move || {
                    client.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
                    let mut greeting = [0u8; 2];
                    client.read_exact(&mut greeting).unwrap();
                    let mut methods = vec![0u8; greeting[1] as usize];
                    client.read_exact(&mut methods).unwrap();
                    client.write_all(&[5, 0]).unwrap();
                    let mut req = [0u8; 4];
                    client.read_exact(&mut req).unwrap();
                    let host = match req[3] {
                        1 => {
                            let mut ip = [0u8; 4];
                            client.read_exact(&mut ip).unwrap();
                            std::net::Ipv4Addr::from(ip).to_string()
                        }
                        3 => {
                            let mut len = [0u8; 1];
                            client.read_exact(&mut len).unwrap();
                            let mut name = vec![0u8; len[0] as usize];
                            client.read_exact(&mut name).unwrap();
                            String::from_utf8(name).unwrap()
                        }
                        _ => return,
                    };
                    let mut port = [0u8; 2];
                    client.read_exact(&mut port).unwrap();
                    let port = u16::from_be_bytes(port);
                    log.lock().unwrap().push(format!("{host}:{port}"));
                    let target = names
                        .iter()
                        .find(|(n, _)| *n == host)
                        .map(|(_, a)| *a)
                        .unwrap_or_else(|| format!("{host}:{port}").parse().unwrap());
                    let Ok(upstream) = TcpStream::connect(target) else {
                        let _ = client.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]);
                        return;
                    };
                    client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
                    client.set_read_timeout(None).unwrap();
                    relay(client, upstream);
                });
            }
        });
        Self { addr, requests }
    }
}

pub fn wait_until(mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + IO_TIMEOUT;
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}
