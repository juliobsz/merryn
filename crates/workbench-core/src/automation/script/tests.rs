use super::*;

fn script(kind: ScriptKind, source: &str) -> Script {
    Script {
        name: "sample".into(),
        kind,
        enabled: true,
        source: source.into(),
    }
}

fn request() -> ParsedRequest {
    ParsedRequest::parse(
        b"GET https://example.test/a?x=a+b&y=%2f HTTP/1.1\r\nX-A: one\r\nx-a: two\r\n\r\n",
    )
    .unwrap()
}
fn response() -> ParsedResponse {
    ParsedResponse::parse(b"HTTP/1.1 404 Not Found\nContent-Length: 1\n\nx").unwrap()
}

#[test]
fn filter_reads_but_does_not_publish_edits() {
    let (mut req, mut res) = (request(), response());
    let result = script(
        ScriptKind::Filter,
        r#"
        request.set_header("X-A","changed");
        request.method == "GET" && request.path == "/a" && request.query("x") == "a b" &&
        request.header("x-a") == "changed" && response.status == 404 && response.body == "x"
    "#,
    )
    .run(Some(&mut req), Some(&mut res), Limits::default())
    .unwrap();
    assert_eq!(result.output, ScriptOutput::Filter(true));
    assert_eq!(req, request());
}
#[test]
fn transform_commits_binary_and_structured_edits() {
    let (mut req, mut res) = (request(), response());
    script(
        ScriptKind::Transform,
        r#"
        request.method = "POST"; request.path = "/new";
        request.set_query("x","a & b"); request.remove_query("unused");
        request.remove_header("x-a"); request.set_header("Y","z");
        request.body = "done";
        response.status = 200; response.bytes = hex_decode("ff00");
        response.set_header("foo","bar"); response.remove_header("foo");
    "#,
    )
    .run(Some(&mut req), Some(&mut res), Limits::default())
    .unwrap();
    assert_eq!(req.target, "https://example.test/new?y=%2f&x=a+%26+b");
    assert_eq!(req.method, "POST");
    assert_eq!(req.body, b"done");
    assert_eq!(req.headers.get("content-length"), Some("4"));
    assert_eq!(req.headers.get("y"), Some("z"));
    assert_eq!(req.headers.get("x-a"), None);
    assert_eq!(res.status, 200);
    assert_eq!(res.reason, "OK");
    assert_eq!(res.body, [255, 0]);
    assert_eq!(res.headers.get("content-length"), Some("2"));
    assert_eq!(res.headers.get("foo"), None);
}
#[test]
fn analyzer_helpers_and_logs() {
    let result=script(ScriptKind::Analyze,r##"
        let s = utf8(base64_decode(base64_encode("abc")));
        let t = url_decode(url_encode(utf8(hex_decode(hex_encode(s)))));
        log(md5(s)); log(sha256(t));
        let v = json_parse(json_stringify(#{item: s}));
        if regex_match(v.item, "^a") { [#{text:regex_replace(v.item, "b", "B"), color:"red"}] } else { [] }
    "##).run(None,None,Limits::default()).unwrap();
    assert_eq!(
        result.log,
        [
            "900150983cd24fb0d6963f7d28e17f72",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        ]
    );
    assert_eq!(
        result.output,
        ScriptOutput::Notes(vec![Note {
            text: "aBc".into(),
            color: Some("red".into())
        }])
    );
}
#[test]
fn errors_have_positions_and_edits_are_atomic() {
    let err = validate("let a = 1;\nlet b = ;").unwrap_err();
    assert_eq!(err.line, 2);
    assert!(err.column > 0);
    let mut req = request();
    let err = script(
        ScriptKind::Transform,
        "request.url = \"/bad\";\n  request.set_header(\"X\",\"bad\\nline\");",
    )
    .run(Some(&mut req), None, Limits::default())
    .unwrap_err();
    assert_eq!(err.line, 2);
    assert!(err.column > 0);
    assert_eq!(req, request());
}
#[test]
fn sandbox_denies_io_and_bounds_work_and_data() {
    for source in [
        r#"import "file" as f;"#,
        r#"read_file("a")"#,
        r#"send("a")"#,
        "sleep(1)",
        r#"eval("true")"#,
        "loop {}",
        r#"let x="123456789"; x+x;"#,
        r#"log("123456");log("123456");"#,
        r#"regex_replace("aaaaa","a","aaaa")"#,
    ] {
        assert!(
            script(ScriptKind::Transform, source)
                .run(
                    None,
                    None,
                    Limits {
                        operations: 200,
                        bytes: 10,
                        ..Limits::default()
                    }
                )
                .is_err(),
            "{source}"
        );
    }
    let err = script(ScriptKind::Filter, "true")
        .run(
            None,
            None,
            Limits {
                timeout: Duration::ZERO,
                ..Limits::default()
            },
        )
        .unwrap_err();
    assert!(err.message.contains("timed out"));
}
#[test]
fn store_roundtrip_disabled_and_wrong_output() {
    let mut s = script(ScriptKind::Filter, "42");
    assert!(s.run(None, None, Limits::default()).is_err());
    s.enabled = false;
    s.source = "true".into();
    assert!(s.run(None, None, Limits::default()).is_err());
    let store = ScriptStore { scripts: vec![s] };
    assert_eq!(
        serde_json::from_slice::<ScriptStore>(&serde_json::to_vec(&store).unwrap()).unwrap(),
        store
    );
}

#[test]
fn targets_with_embedded_urls_and_duplicate_query_parameters() {
    let mut req = request();
    req.target = "/redirect?url=https://a.test/p&x=1&x=2#fragment".into();
    script(ScriptKind::Transform,r#"
        if request.path != "/redirect" || request.query("url") != "https://a.test/p" {throw "bad target";}
        request.remove_query("x"); request.path="/next";
    "#).run(Some(&mut req),None,Limits::default()).unwrap();
    assert_eq!(req.target, "/next?url=https://a.test/p#fragment");
}

#[test]
fn bounds_inputs_and_rolls_back_oversized_edits() {
    let mut req = request();
    let limits = Limits {
        bytes: 80,
        ..Limits::default()
    };
    let original = req.clone();
    assert!(
        script(
            ScriptKind::Transform,
            r#"request.body="012345678901234567890123456789";"#
        )
        .run(Some(&mut req), None, limits)
        .is_err()
    );
    assert_eq!(req, original);
    req.body = vec![0; 100];
    assert!(
        script(ScriptKind::Filter, "true")
            .run(Some(&mut req), None, limits)
            .is_err()
    );
    assert!(validate(&" ".repeat(MAX_SOURCE + 1)).is_err());
}
