use super::*;
use serde_json::json;
fn read(body: Body) -> Value {
    let b = convert(&body.bytes, &body.content_type, Format::Json).unwrap();
    serde_json::from_slice(&b.bytes).unwrap()
}

#[test]
fn nested_brackets_and_duplicates() {
    let form = convert(
        br#"{"user":{"name":"A B","roles":["x","y"]},"x":"a+b"}"#,
        "application/problem+json",
        Format::Form,
    )
    .unwrap();
    let s = std::str::from_utf8(&form.bytes).unwrap();
    assert!(s.contains("user%5Broles%5D%5B0%5D=x"));
    assert!(s.contains("user%5Bname%5D=A+B"));
    assert_eq!(
        read(form),
        json!({"user":{"name":"A B","roles":["x","y"]},"x":"a+b"})
    );
    assert_eq!(
        read(Body {
            content_type: "application/x-www-form-urlencoded".into(),
            bytes: b"a=1&a=2&b[]=x&b[]=y".to_vec()
        }),
        json!({"a":["1","2"],"b":["x","y"]})
    );
}

#[test]
fn multipart_roundtrip() {
    let v = json!({"name":"É &\r\nHello","User":{"roles":["one","two"]}});
    let b = convert(
        &serde_json::to_vec(&v).unwrap(),
        "application/json",
        Format::Multipart,
    )
    .unwrap();
    assert!(b.content_type.starts_with("multipart/form-data; boundary="));
    assert_eq!(read(b), v);
}

#[test]
fn multipart_boundary_and_files() {
    let ct = "multipart/form-data; boundary=\"XyZ\"";
    let s=b"--XyZ\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\nfoo\r\n--XyZmore\r\n--XyZ--\r\n";
    let out = convert(s, ct, Format::Json).unwrap();
    assert_eq!(read(out), json!({"a":"foo\r\n--XyZmore"}));
    let file=b"--XyZ\r\nContent-Disposition: form-data; name=\"a\"; filename=\"foo\"\r\n\r\nabc\r\n--XyZ--";
    assert_eq!(convert(file, ct, Format::Json), Err(Error::Multipart));
}

#[test]
fn xml_types() {
    let v = json!({"not a name":["<&\n\r",42,null,true,{}],"":"\"","root":"α"});
    let b = convert(
        &serde_json::to_vec(&v).unwrap(),
        "application/json",
        Format::Xml,
    )
    .unwrap();
    assert_eq!(read(b), v);
    let ordinary = convert(
        br#"<data k="v"><a>1</a><a>2</a><b>&amp;</b></data>"#,
        "text/xml",
        Format::Json,
    )
    .unwrap();
    assert_eq!(read(ordinary), json!({"@k":"v","a":["1","2"],"b":"&"}));
}

#[test]
fn rewrite_atomic() {
    let mut req=ParsedRequest::parse(b"POST / HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: 1\r\nContent-Length: 2\r\nX-Other: yes\r\n\r\n{}").unwrap();
    rewrite(&mut req, Format::Form).unwrap();
    assert!(req.body.is_empty());
    assert_eq!(
        req.headers.get_all("content-length").collect::<Vec<_>>(),
        ["0"]
    );
    assert_eq!(req.headers.get("x-other"), Some("yes"));
    req.headers.set("Transfer-Encoding", "chunked");
    let before = req.clone();
    assert_eq!(rewrite(&mut req, Format::Json), Err(Error::Encoded));
    assert_eq!(req, before);
}

#[test]
fn pretty_prints() {
    assert_eq!(
        pretty(br#"{"x":1}"#, Pretty::Json).unwrap(),
        "{\n  \"x\": 1\n}"
    );
    assert_eq!(
        pretty(b"<r><a>x</a><b/></r>", Pretty::Xml).unwrap(),
        "<r>\n  <a>x</a>\n  <b/>\n</r>"
    );
    assert_eq!(
        pretty(b"<p>x <b>y</b> z</p>", Pretty::Xml).unwrap(),
        "<p>x <b>y</b> z</p>"
    );
    let h = pretty(
        br#"<div data-x=">"><br><pre> a  b </pre><script>if(a<b){}</script></div>"#,
        Pretty::Html,
    )
    .unwrap();
    assert!(h.contains("\n  <br>\n  <pre> a  b </pre>\n  <script>if(a<b){}</script>\n</div>"));
}

#[test]
fn bad_input() {
    assert_eq!(
        pretty(&vec![0; MAX_BYTES + 1], Pretty::Xml),
        Err(Error::Limit)
    );
    assert!(pretty(b"<x>", Pretty::Xml).is_err());
    for f in ["a[9999999]=x", "k=%ff", "x=1&x[y]=z", "x=%Q"] {
        assert!(
            convert(
                f.as_bytes(),
                "application/x-www-form-urlencoded",
                Format::Json
            )
            .is_err()
        )
    }
    assert!(
        convert(
            b"<!DOCTYPE x [<!ENTITY y 'foo'>]><x>&y;</x>",
            "application/xml",
            Format::Json
        )
        .is_err()
    );
}

#[test]
fn every_format_pair_preserves_text_fields() {
    let value = json!({"name":"é & = +","rows":[{"v":"1"},{"v":"2"}]});
    let formats = [Format::Json, Format::Xml, Format::Form, Format::Multipart];
    for from in formats {
        let input = convert(
            &serde_json::to_vec(&value).unwrap(),
            "application/json",
            from,
        )
        .unwrap();
        for to in formats {
            let result = convert(&input.bytes, &input.content_type, to).unwrap();
            assert_eq!(read(result), value, "{from:?} to {to:?}");
        }
    }
}

#[test]
fn pretty_limits_indentation_amplification() {
    let deep = format!("{}0{}", "[".repeat(60), " ]".repeat(60));
    let input = format!("[{}]", vec![deep; 200].join(","));
    assert!(input.len() < MAX_BYTES);
    assert_eq!(pretty(input.as_bytes(), Pretty::Json), Err(Error::Limit));
}
