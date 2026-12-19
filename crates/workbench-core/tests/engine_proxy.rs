//! The shared engine's proxy: interception of any `CONNECT` host, pass-through,
//! upstream validation and ignore-errors mode, several listeners at once,
//! upstream HTTP and SOCKS5 proxies, client certificates and invisible mode.

mod engine_support;

use std::io::Write;
use std::net::SocketAddr;
use std::thread;
use std::time::{Duration, Instant};

use engine_support::*;
use workbench_core::engine::{
    ClientCertificate, DnsOverride, ListenerSpec, UpstreamProxy, UpstreamProxyKind,
};
use workbench_core::{
    CaptureConfig, ErrorCategory, ExchangeState, ListOrder, ProxySettings, StopCause,
};

fn loopback() -> std::net::IpAddr {
    "127.0.0.1".parse().unwrap()
}

fn start(env: &mut Env) -> SocketAddr {
    env.core
        .start_capture(CaptureConfig::loopback(0))
        .unwrap()
        .bind_addr
}

fn settings(env: &mut Env, settings: ProxySettings) {
    env.core.engine().unwrap().set_settings(settings).unwrap();
}

/// Any hostname is intercepted with a leaf from the project CA; the origin
/// is reached through a DNS override and validated against an extra root.
/// Both bodies are recorded. Ignore-errors mode accepts an untrusted origin
/// and records the failure category.
#[test]
fn intercepts_any_host_with_dns_override_and_extra_roots() {
    let mut env = Env::new("mitm");
    let pki = Pki::new("engine test origin root");
    let (chain, key) = pki.leaf(&["shop.example"]);
    let origin = Origin::tls(chain, key);
    let port = origin.addr.port();
    settings(
        &mut env,
        ProxySettings {
            dns_overrides: vec![DnsOverride {
                host: "*.example".into(),
                address: loopback(),
            }],
            tls: workbench_core::engine::TlsOptions {
                trust_native_roots: false,
                extra_roots_pem: vec![pki.pem()],
                ..Default::default()
            },
            ..ProxySettings::default()
        },
    );
    let listener = start(&mut env);

    let tcp = connect_tunnel(listener, &format!("shop.example:{port}"));
    let mut tls = tls_client(tcp, &env.project_ca, "shop.example").expect("project CA leaf");
    let presented = tls.conn.peer_certificates().unwrap().to_vec();
    assert_eq!(presented.last().unwrap(), &env.project_ca);
    write!(
        tls,
        "POST /cart?id=7 HTTP/1.1\r\nHost: shop.example:{port}\r\nContent-Length: 9\r\n\r\nitem=book"
    )
    .unwrap();
    let reply = read_reply(&mut tls);
    assert_eq!(reply.status, 200, "{}", reply.head);
    assert_eq!(reply.body, b"echo:/cart?id=7");
    // Keep-alive: a second request in the same session.
    write!(
        tls,
        "GET /two HTTP/1.1\r\nHost: shop.example:{port}\r\n\r\n"
    )
    .unwrap();
    assert_eq!(read_reply(&mut tls).body, b"echo:/two");
    tls.conn.send_close_notify();
    let _ = tls.flush();
    drop(tls);

    let rows = env.wait_settled(3);
    let connect = &rows[0];
    assert_eq!(connect.method, "CONNECT");
    assert_eq!(connect.scheme.as_deref(), Some("https"), "inspected tunnel");
    assert!(workbench_core::browse::is_inspected_tunnel(connect));
    assert!(!workbench_core::browse::is_opaque_tunnel(connect));
    let reason = connect.terminal_reason.as_deref().unwrap();
    assert!(reason.contains("inspected TLS session"), "{reason}");
    assert!(reason.contains("upstream trust: verified"), "{reason}");
    let post = env.core.read_exchange(rows[1].id).unwrap();
    assert_eq!(post.summary.method, "POST");
    assert_eq!(post.summary.authority, format!("shop.example:{port}"));
    assert_eq!(post.summary.scheme.as_deref(), Some("https"));
    assert_eq!(post.summary.source, "proxy");
    assert_eq!(env.body(post.request.body.unwrap().id), b"item=book");
    assert_eq!(
        env.body(post.response.unwrap().body.unwrap().id),
        b"echo:/cart?id=7"
    );
    assert_eq!(origin.seen().len(), 2);
    assert_eq!(origin.seen()[0].body, b"item=book");

    // Strict validation without the root: the exchange fails with the
    // category, the client gets a 502.
    let mut strict = env.core.engine().unwrap().settings();
    strict.tls.extra_roots_pem.clear();
    settings(&mut env, strict.clone());
    let tcp = connect_tunnel(listener, &format!("shop.example:{port}"));
    let mut tls = tls_client(tcp, &env.project_ca, "shop.example").unwrap();
    write!(tls, "GET /strict HTTP/1.1\r\nHost: shop.example\r\n\r\n").unwrap();
    assert_eq!(read_reply(&mut tls).status, 502);
    drop(tls);
    let rows = env.wait_settled(5);
    assert_eq!(rows[4].state, ExchangeState::Failed);
    assert_eq!(
        rows[4].error_category,
        Some(ErrorCategory::UpstreamConnectFailed)
    );
    assert!(
        rows[4]
            .terminal_reason
            .as_deref()
            .unwrap()
            .contains("unknown_issuer")
    );

    // Ignore-errors mode: forwarded, with the category recorded.
    strict.tls.ignore_upstream_errors = true;
    settings(&mut env, strict);
    let tcp = connect_tunnel(listener, &format!("shop.example:{port}"));
    let mut tls = tls_client(tcp, &env.project_ca, "shop.example").unwrap();
    write!(tls, "GET /ignored HTTP/1.1\r\nHost: shop.example\r\n\r\n").unwrap();
    assert_eq!(read_reply(&mut tls).body, b"echo:/ignored");
    drop(tls);
    let rows = env.wait_settled(7);
    assert_eq!(rows[6].state, ExchangeState::Complete);
    let reason = rows[6].terminal_reason.as_deref().unwrap();
    assert!(reason.contains("unknown_issuer accepted"), "{reason}");

    env.core.stop_capture().unwrap();
}

/// A pass-through host keeps end-to-end TLS with the origin and stores no
/// content at all.
#[test]
fn pass_through_host_stores_zero_content() {
    let mut env = Env::new("passthrough");
    let pki = Pki::new("pass-through origin root");
    let (chain, key) = pki.leaf(&["bank.example"]);
    let origin = Origin::tls(chain, key);
    settings(
        &mut env,
        ProxySettings {
            pass_through: vec!["*.example".into(), "bank.example".into()],
            dns_overrides: vec![DnsOverride {
                host: "bank.example".into(),
                address: loopback(),
            }],
            ..ProxySettings::default()
        },
    );
    let listener = start(&mut env);
    let tcp = connect_tunnel(listener, &format!("bank.example:{}", origin.addr.port()));
    let mut tls = tls_client(tcp, &pki.der, "bank.example").expect("origin's own chain");
    write!(
        tls,
        "POST /secret HTTP/1.1\r\nHost: bank.example\r\nContent-Length: 17\r\n\r\npass-through-body"
    )
    .unwrap();
    assert_eq!(read_reply(&mut tls).body, b"echo:/secret");
    drop(tls);
    let rows = env.wait_settled(1);
    assert_eq!(rows[0].method, "CONNECT");
    assert_eq!(rows[0].scheme, None, "opaque tunnel");
    assert!(workbench_core::browse::is_opaque_tunnel(&rows[0]));
    assert!(
        rows[0]
            .terminal_reason
            .as_deref()
            .unwrap()
            .contains("tunneled content was not captured")
    );
    let detail = env.core.read_exchange(rows[0].id).unwrap();
    assert!(detail.request.headers.is_empty() && detail.request.body.is_none());
    env.core.stop_capture().unwrap();
    env.core.close_project().unwrap();
    let bytes = env.project_bytes();
    assert!(!contains(&bytes, b"pass-through-body"));
    assert!(!contains(&bytes, b"echo:/secret"));
}

/// Two listeners capture at once into one project; stopping one finalizes
/// only its own records while the other keeps serving.
#[test]
fn two_listeners_capture_concurrently_and_stop_independently() {
    let mut env = Env::new("two-listeners");
    let origin = Origin::plain();
    let first = start(&mut env);
    let engine = env.core.engine().unwrap();
    let second = engine
        .start_listener_blocking(CaptureConfig::loopback(0))
        .unwrap();
    assert_ne!(first, second.bind_addr);
    assert_eq!(engine.listeners().len(), 2);

    let origin_addr = origin.addr;
    let get = move |listener: SocketAddr, path: &str| {
        proxy_request(
            listener,
            &format!(
                "GET http://{0}{path} HTTP/1.1\r\nHost: {0}\r\nConnection: close\r\n\r\n",
                origin_addr
            ),
        )
    };
    // A slow request on the first listener stays in flight while the second
    // listener stops.
    let slow = thread::spawn(move || get(first, "/slow"));
    assert!(wait_until(|| !origin.seen().is_empty()));
    assert_eq!(get(second.bind_addr, "/b").body, b"echo:/b");
    let report = engine
        .stop_listener_blocking(second.listener_id, StopCause::Stop)
        .unwrap();
    assert!(report.is_clean(), "{report:?}");
    assert_eq!(report.finalized.exchanges_interrupted, 0);
    assert_eq!(slow.join().unwrap().body, b"echo:/slow");
    assert_eq!(get(first, "/a").body, b"echo:/a");

    let rows = env.wait_settled(3);
    assert!(rows.iter().all(|r| r.state == ExchangeState::Complete));
    let listeners: std::collections::BTreeSet<String> = rows
        .iter()
        .map(|r| {
            env.core
                .read_connection(r.connection_id.unwrap())
                .unwrap()
                .listener
        })
        .collect();
    assert_eq!(listeners.len(), 2, "{listeners:?}");
    assert!(env.core.stop_capture().unwrap().unwrap().is_clean());
}

/// Non-loopback binds require `allow_remote`; a wildcard bind refuses
/// requests addressed to itself.
#[test]
fn remote_binds_need_allow_remote() {
    let mut env = Env::new("remote");
    let mut config = CaptureConfig::loopback(0);
    config.bind_addr = "0.0.0.0:0".parse().unwrap();
    assert!(env.core.start_capture(config.clone()).is_err());
    config.allow_remote = true;
    let info = env.core.start_capture(config).unwrap();
    let port = info.bind_addr.port();
    let local = SocketAddr::from(([127, 0, 0, 1], port));
    let reply = proxy_request(
        local,
        &format!("GET http://127.0.0.1:{port}/loop HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
    );
    assert_eq!(reply.status, 502, "self loop refused");
    env.core.stop_capture().unwrap();
}

/// Every upstream connection goes through an upstream HTTP proxy with
/// `CONNECT` and basic authentication.
#[test]
fn chains_through_an_upstream_http_proxy() {
    let mut env = Env::new("http-proxy");
    let origin = Origin::plain();
    let upstream = HttpProxy::spawn();
    settings(
        &mut env,
        ProxySettings {
            upstream_proxy: Some(UpstreamProxy {
                kind: UpstreamProxyKind::Http,
                host: "127.0.0.1".into(),
                port: upstream.addr.port(),
                username: Some("user".into()),
                password: Some("pw".into()),
                bypass: Vec::new(),
            }),
            ..ProxySettings::default()
        },
    );
    let listener = start(&mut env);
    let reply = proxy_request(
        listener,
        &format!(
            "GET http://{0}/chained HTTP/1.1\r\nHost: {0}\r\nConnection: close\r\n\r\n",
            origin.addr
        ),
    );
    assert_eq!(reply.body, b"echo:/chained");
    let heads = upstream.heads.lock().unwrap().clone();
    assert_eq!(heads.len(), 1);
    assert!(
        heads[0].starts_with(&format!("CONNECT {} HTTP/1.1", origin.addr)),
        "{}",
        heads[0]
    );
    // base64("user:pw")
    assert_eq!(
        header(&heads[0], "proxy-authorization").as_deref(),
        Some("Basic dXNlcjpwdw==")
    );
    env.wait_settled(1);
    env.core.stop_capture().unwrap();
}

/// A SOCKS5 upstream resolves host names itself.
#[test]
fn chains_through_a_socks5_proxy() {
    let mut env = Env::new("socks");
    let origin = Origin::plain();
    let socks = Socks5Proxy::spawn(vec![("socks-origin.test".into(), origin.addr)]);
    settings(
        &mut env,
        ProxySettings {
            upstream_proxy: Some(UpstreamProxy {
                kind: UpstreamProxyKind::Socks5,
                host: "127.0.0.1".into(),
                port: socks.addr.port(),
                username: None,
                password: None,
                bypass: Vec::new(),
            }),
            ..ProxySettings::default()
        },
    );
    let listener = start(&mut env);
    let reply = proxy_request(
        listener,
        "GET http://socks-origin.test:8081/via-socks HTTP/1.1\r\nHost: socks-origin.test:8081\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(reply.body, b"echo:/via-socks");
    assert_eq!(
        socks.requests.lock().unwrap().as_slice(),
        ["socks-origin.test:8081".to_string()]
    );
    let rows = env.wait_settled(1);
    assert_eq!(rows[0].authority, "socks-origin.test:8081");
    env.core.stop_capture().unwrap();
}

/// An invisible listener serves plain HTTP routed by `Host` and TLS routed
/// by SNI, without any proxy configuration in the client.
#[test]
fn invisible_mode_routes_plain_http_by_host_and_tls_by_sni() {
    let mut env = Env::new("invisible");
    let plain = Origin::plain();
    let pki = Pki::new("invisible origin root");
    let (chain, key) = pki.leaf(&["secure.invisible.test"]);
    let secure = Origin::tls(chain, key);
    settings(
        &mut env,
        ProxySettings {
            dns_overrides: vec![DnsOverride {
                host: "*.invisible.test".into(),
                address: loopback(),
            }],
            tls: workbench_core::engine::TlsOptions {
                trust_native_roots: false,
                extra_roots_pem: vec![pki.pem()],
                ..Default::default()
            },
            ..ProxySettings::default()
        },
    );
    let mut config = CaptureConfig::from_spec(&ListenerSpec {
        bind: "127.0.0.1:0".parse().unwrap(),
        invisible: true,
        invisible_tls_port: secure.addr.port(),
        ..ListenerSpec::default()
    });
    config.drain_timeout = Duration::from_secs(2);
    let listener = env.core.start_capture(config).unwrap().bind_addr;

    // Plain HTTP in origin form: the Host header picks the upstream.
    let reply = proxy_request(
        listener,
        &format!(
            "GET /plain HTTP/1.1\r\nHost: app.invisible.test:{}\r\nConnection: close\r\n\r\n",
            plain.addr.port()
        ),
    );
    assert_eq!(reply.body, b"echo:/plain");

    // TLS straight to the listener: SNI picks the host and the leaf.
    let mut tls = tls_client(connect(listener), &env.project_ca, "secure.invisible.test")
        .expect("leaf for the SNI name");
    write!(
        tls,
        "GET /tls HTTP/1.1\r\nHost: secure.invisible.test\r\n\r\n"
    )
    .unwrap();
    assert_eq!(read_reply(&mut tls).body, b"echo:/tls");
    tls.conn.send_close_notify();
    let _ = tls.flush();
    drop(tls);

    let rows = env.wait_settled(2);
    assert_eq!(rows[0].scheme.as_deref(), Some("http"));
    assert_eq!(rows[1].scheme.as_deref(), Some("https"));
    assert_eq!(
        rows[1].authority,
        format!("secure.invisible.test:{}", secure.addr.port())
    );
    let conn = env
        .core
        .read_connection(rows[1].connection_id.unwrap())
        .unwrap();
    assert_eq!(conn.negotiated_protocol, "http/1.1 over tls (invisible)");
    assert_eq!(secure.seen().len(), 1);
    env.core.stop_capture().unwrap();
}

/// Client certificates are presented to matching upstream hosts.
#[test]
fn presents_client_certificates_to_matching_hosts() {
    let mut env = Env::new("mtls");
    let server_pki = Pki::new("mtls server root");
    let client_pki = Pki::new("mtls client root");
    let (chain, key) = server_pki.leaf(&["mtls.example"]);
    let origin = Origin::tls_with(chain, key, Some(&client_pki));
    let (cert_pem, key_pem) = client_pki.client_identity("workbench client");
    let base = ProxySettings {
        dns_overrides: vec![DnsOverride {
            host: "mtls.example".into(),
            address: loopback(),
        }],
        tls: workbench_core::engine::TlsOptions {
            trust_native_roots: false,
            extra_roots_pem: vec![server_pki.pem()],
            ..Default::default()
        },
        ..ProxySettings::default()
    };
    settings(&mut env, base.clone());
    let listener = start(&mut env);
    let authority = format!("mtls.example:{}", origin.addr.port());
    let project_ca = env.project_ca.clone();
    let fetch = |path: &str| {
        let tcp = connect_tunnel(listener, &authority);
        let mut tls = tls_client(tcp, &project_ca, "mtls.example").unwrap();
        write!(tls, "GET {path} HTTP/1.1\r\nHost: mtls.example\r\n\r\n").unwrap();
        read_reply(&mut tls).status
    };
    assert_eq!(
        fetch("/without"),
        502,
        "origin demands a client certificate"
    );
    settings(
        &mut env,
        ProxySettings {
            client_certificates: vec![ClientCertificate {
                host: "*.example".into(),
                cert_pem,
                key_pem,
            }],
            ..base
        },
    );
    assert_eq!(fetch("/with"), 200);
    assert_eq!(origin.seen().len(), 1);
    env.core.stop_capture().unwrap();
}

/// Settings persist in the project's tool store and survive reopen.
#[test]
fn settings_persist_in_the_tool_store() {
    let mut env = Env::new("settings");
    let wanted = ProxySettings {
        pass_through: vec!["*.bank.test".into()],
        listeners: vec![ListenerSpec {
            bind: "127.0.0.1:18080".parse().unwrap(),
            ..ListenerSpec::default()
        }],
        ..ProxySettings::default()
    };
    settings(&mut env, wanted.clone());
    let mut invalid = wanted.clone();
    invalid.dns_overrides.push(DnsOverride {
        host: "a*b".into(),
        address: loopback(),
    });
    assert!(env.core.engine().unwrap().set_settings(invalid).is_err());
    let path = env.path();
    env.core.close_project().unwrap();
    env.core.open_project(&path).unwrap();
    assert_eq!(env.core.engine().unwrap().settings(), wanted);
    let stored: ProxySettings = env
        .core
        .tool_store()
        .unwrap()
        .get("proxy.settings", "current")
        .unwrap()
        .unwrap();
    assert_eq!(stored, wanted);
    // Writes through the core keep working while the engine owns the project.
    env.core.save_history_filter("gets", "method=GET").unwrap();
    assert_eq!(env.core.saved_history_filters().unwrap().len(), 1);
    let started = Instant::now();
    env.core.close_project().unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    let _ = ListOrder::Ascending;
}
