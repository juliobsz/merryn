mod common;
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tempfile::tempdir;

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn binary() -> Command {
    Command::new(env!("CARGO_BIN_EXE_workbench-server"))
}

fn request(addr: &str, token: &str, method: &str, path: &str, payload: Value) -> (u16, Value) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let body = if payload.is_null() {
        String::new()
    } else {
        payload.to_string()
    };
    let auth = if token.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {token}\r\n")
    };
    write!(stream,"{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    (
        head[9..12].parse().unwrap(),
        if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(body).unwrap()
        },
    )
}

#[test]
fn authenticated_api_and_mcp() {
    let dir = tempdir().unwrap();
    let project = dir.path().join("test.db");
    let mut server = Server(
        binary()
            .args([
                "--api",
                "127.0.0.1:0",
                "--listen",
                "127.0.0.1:0",
                "--create",
                "--project",
            ])
            .arg(&project)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut startup = BufReader::new(server.0.stderr.take().unwrap())
        .lines()
        .map(|line| line.unwrap());
    assert!(
        startup
            .next()
            .unwrap()
            .starts_with("Proxy listening on 127.0.0.1:")
    );
    let line = startup.next().unwrap();
    let addr = line.split_whitespace().nth(3).unwrap();
    let path = dir.path().join("test.db.token");
    assert!(workbench_core::project::is_user_private(&path).unwrap());
    let token = fs::read_to_string(path).unwrap();
    let token = token.trim();
    assert_eq!(token.len(), 64);
    assert_eq!(request(addr, "", "GET", "/health", Value::Null).0, 401);
    assert_eq!(request(addr, "wrong", "POST", "/mcp", json!({})).0, 401);
    let api = |method: &str, path: &str, input: Value| {
        let (status, result) = request(addr, token, method, path, input);
        assert_eq!(status, 200, "{method} {path} {result}");
        result
    };
    let get = |path: &str| api("GET", path, Value::Null);
    assert_eq!(get("/health")["ok"], true);
    assert_eq!(get("/project")["name"], "test.db");
    assert_eq!(get("/listeners").as_array().unwrap().len(), 1);
    let l = api("POST", "/listeners", json!({"bind":"127.0.0.1:0"}));
    assert_eq!(
        api("DELETE", &format!("/listeners/{}", l["id"]), Value::Null)["stopped"],
        l["id"]
    );
    assert_eq!(
        request(
            addr,
            token,
            "POST",
            "/listeners",
            json!({"bind":"0.0.0.0:0","allow_remote":true})
        )
        .0,
        400
    );
    api(
        "PUT",
        "/settings",
        json!({"pass_through":["example.test"],"listeners":[{"bind":"127.0.0.1:0","auto_start":true}]}),
    );
    assert_eq!(get("/settings")["pass_through"], json!(["example.test"]));
    let (target, task) = common::origin(vec!["hello".into(), "second".into()]);
    let send = |method: &str, path: &str| {
        api(
            "POST",
            "/send",
            json!({"target":target,"raw":format!("{method} {path} HTTP/1.1\r\nHost: local.test\r\nAuthorization: Bearer hidden\r\nContent-Length: 0\r\n\r\n")}),
        )
    };
    let first = send("GET", "/test?a=1")["exchange_id"].clone();
    let second = send("POST", "/next")["exchange_id"].clone();
    assert!(
        task.join().unwrap()[0]
            .0
            .starts_with("GET /test?a=1 HTTP/1.1")
    );
    let page = get("/exchanges?limit=1");
    assert_eq!(page["items"][0]["id"], second);
    assert_eq!(
        get(&format!(
            "/exchanges?limit=1&before={}",
            page["next_before"]
        ))["items"][0]["id"],
        first
    );
    assert_eq!(
        get("/exchanges?filter=req.method+eq+GET")["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        get("/exchanges?filter=req.method+eq+GET")["items"][0]["id"],
        first
    );
    assert_eq!(
        get(&format!("/exchanges/{first}"))["response"]["body_base64"],
        "aGVsbG8="
    );
    assert_eq!(get("/search?q=hello")["items"][0]["id"], first);
    assert_eq!(
        get("/sitemap")["hosts"][&target[7..]],
        json!(["/next", "/test"])
    );
    let findings = api("POST", "/passive-scan", json!({"ids":[first]}));
    assert!(findings["total"].as_u64().unwrap() > 0);
    assert_eq!(get("/findings")["total"], findings["total"]);
    let rpc = |method: &str, params: Value| {
        api(
            "POST",
            "/mcp",
            json!({"jsonrpc":"2.0","id":9,"method":method,"params":params}),
        )
    };
    assert_eq!(
        rpc("initialize", json!({"protocolVersion":"2025-06-18"}))["result"]["protocolVersion"],
        "2025-06-18"
    );
    assert_eq!(
        rpc("tools/list", json!({}))["result"]["tools"]
            .as_array()
            .unwrap()
            .len(),
        7
    );
    let model = rpc(
        "tools/call",
        json!({"name":"get_exchange","arguments":{"id":first}}),
    )
    .to_string();
    assert!(
        model.contains("<traffic>")
            && model.contains("[redacted]")
            && !model.contains("hidden")
            && !model.contains("private-value")
    );
    assert!(
        rpc(
            "tools/call",
            json!({"name":"send_request","arguments":{"approved":true}})
        )
        .to_string()
        .contains("requires approval")
    );
    assert_eq!(
        request(
            addr,
            token,
            "POST",
            "/mcp",
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .0,
        202
    );
    #[cfg(unix)]
    {
        assert!(
            Command::new("kill")
                .args(["-TERM", &server.0.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        assert!(server.0.wait().unwrap().success());
        let mut core = workbench_core::WorkbenchCore::new();
        core.open_project(&project).unwrap();
        assert_eq!(
            core.engine().unwrap().settings().pass_through,
            ["example.test"]
        );
        core.close_project().unwrap();
    }
}

#[test]
fn stdio_round_trip_and_policy() {
    let dir = tempdir().unwrap();
    let policy = dir.path().join("policy.json");
    fs::write(&policy, r#"{"search":"deny","run_passive_scan":"allow"}"#).unwrap();
    let mut child = binary()
        .args(["mcp", "--create", "--project"])
        .arg(dir.path().join("db"))
        .arg("--policy")
        .arg(policy)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for (id, method, params) in [
        (1, "initialize", json!({})),
        (2, "tools/list", json!({})),
        (3, "tools/call", json!({"name":"list_exchanges"})),
        (
            4,
            "tools/call",
            json!({"name":"search","arguments":{"q":"q"}}),
        ),
        (
            5,
            "tools/call",
            json!({"name":"run_passive_scan","arguments":{"ids":[]}}),
        ),
    ] {
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let replies: Vec<Value> = std::str::from_utf8(&output.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(replies.len(), 5);
    assert_eq!(replies[0]["id"], 1);
    assert!(replies[0]["result"]["capabilities"]["tools"].is_object());
    assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 7);
    assert_eq!(replies[2]["result"]["isError"], false);
    assert!(replies[3].to_string().contains("denied by policy"));
    assert!(replies[4].to_string().contains("select 1 to 100"));
}

#[test]
fn rejects_remote_before_creating_project() {
    let dir = tempdir().unwrap();
    for flag in ["--api", "--listen"] {
        let path = dir.path().join("db");
        let o = binary()
            .args([flag, "0.0.0.0:0", "--create", "--project"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            !o.status.success() && String::from_utf8_lossy(&o.stderr).contains("--allow-remote")
        );
        assert!(!path.exists());
    }
}
