use super::*;
use FieldKind::*;

fn find(raw: &[u8], kind: FieldKind, name: &str) -> Field {
    inspect_raw(raw)
        .unwrap()
        .into_iter()
        .find(|f| f.kind == kind && f.name == name)
        .unwrap()
}

#[test]
fn raw_offsets_and_length_keep_unrelated_bytes() {
    let raw=b"\nPOST   http://x/a%2Fb/c?tag&x=a+b&x=3  HTTP/1.1\nX-Note:\t hi  \nCookie: a=foo;  b=two=2\nContent-Type: application/x-www-form-urlencoded\ncontent-Length:\t7  \n\nx=1&x=2";
    let fields = inspect_raw(raw).unwrap();
    let f = fields.iter().rev().find(|f| f.kind == Form).unwrap();
    assert_eq!(&raw[f.range.clone()], b"2");
    let new = apply_raw_edit(raw, f, "a b&c").unwrap();
    assert_eq!(
        String::from_utf8(new.clone()).unwrap(),
        std::str::from_utf8(raw)
            .unwrap()
            .replace("x=2", "x=a+b%26c")
            .replace("\t7  ", "\t13  ")
    );
    assert_eq!(apply_raw_edit(&new, f, "a"), Err(EditError::StaleField));
    for (kind, name, expected, replacement, fragment) in [
        (Path, "0", "a/b", "a/b c", "/a%2Fb%20c/c"),
        (Query, "tag", "", "yes", "?tag=yes&"),
        (Query, "x", "a b", "a b+c", "x=a+b%2Bc&x=3"),
        (Cookie, "b", "two=2", "three", "a=foo;  b=three\n"),
        (Header, "X-Note", "hi", "ok", "X-Note:\t ok  \n"),
    ] {
        let field = find(raw, kind, name);
        assert_eq!(field.value, expected);
        let edited = apply_raw_edit(raw, &field, replacement).unwrap();
        assert!(std::str::from_utf8(&edited).unwrap().contains(fragment));
    }
}

#[test]
fn json_paths_duplicates_scalars_and_escapes() {
    let raw = br#"POST / HTTP/1.1
Content-Type: application/problem+json

{ "a/b~": [1e-2, {"x": "old\"!"},false,null], "k":1, "k":2 }"#;
    let req = ParsedRequest::parse(raw).unwrap();
    let fields = inspect_request(&req);
    let json: Vec<_> = fields.iter().filter(|f| f.kind == Json).collect();
    assert_eq!(json.len(), 6);
    assert_eq!(json[0].value, "1e-2");
    assert_eq!(json[1].name, "/a~1b~0/1/x");
    assert_eq!(json[1].value, "old\"!");
    assert_eq!(json[4].name, json[5].name);
    let updated = apply_edit(&req, json[1], "café\n\"").unwrap();
    assert_eq!(
        String::from_utf8_lossy(&updated.body),
        r#"{ "a/b~": [1e-2, {"x": "café\n\""},false,null], "k":1, "k":2 }"#
    );
    assert_eq!(
        updated.headers.get("content-length").unwrap(),
        updated.body.len().to_string()
    );
    assert_eq!(apply_edit(&req, json[0], "x"), Err(EditError::InvalidValue));
    assert!(apply_edit(&req, json[2], "true").is_ok());
    assert_eq!(apply_edit(&req, json[0], "1e-2").unwrap(), req);
}

#[test]
fn layered_url_base64_html() {
    let raw = b"GET /?p=Jmx0Ow%3D%3D HTTP/1.1\r\nX: &#x41;&#66;&amp;\r\n\r\n";
    let field = find(raw, Query, "p");
    assert_eq!(field.value, "<");
    assert!(matches!(
        field.chain[..],
        [
            Encoding::Url { .. },
            Encoding::Base64 { .. },
            Encoding::Html
        ]
    ));
    let edited = apply_raw_edit(raw, &field, ">").unwrap();
    assert!(edited.starts_with(b"GET /?p=Jmd0Ow%3D%3D "));
    assert_eq!(find(raw, Header, "X").value, "AB&");
}

#[test]
fn jwt_payload_only() {
    let raw =
        b"GET / HTTP/1.1\r\nAuthorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJhIjoxfQ.sig\r\n\r\n";
    let field = find(raw, Header, "Authorization");
    assert_eq!(field.value, r#"{"a":1}"#);
    let new = apply_raw_edit(raw, &field, r#"{"a":2}"#).unwrap();
    assert_eq!(
        new,
        b"GET / HTTP/1.1\r\nAuthorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJhIjoyfQ.sig\r\n\r\n"
    );
    assert!(apply_raw_edit(raw, &field, "invalid").is_err());
}

#[test]
fn multipart_boundary_lines_and_binary_neighbors() {
    let raw=b"POST / HTTP/1.1\r\nContent-Type: multipart/form-data; boundary=\"Ab\"\r\n\r\n--Ab\r\nContent-Disposition: form-data; name=\"a;b\"\r\n\r\nwithin--Ab\r\n--Abc\r\n--Ab\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a\"\r\n\r\n\xff\0\r\n--Ab--\r\n";
    let field = find(raw, Multipart, "a;b");
    assert_eq!(field.value, "within--Ab\r\n--Abc");
    let edited = apply_raw_edit(raw, &field, "new").unwrap();
    assert_eq!(find(&edited, Multipart, "a;b").value, "new");
    assert!(edited.ends_with(b"\xff\0\r\n--Ab--\r\n"));
    assert!(apply_raw_edit(raw, &field, "x\r\n--Ab--\r\n").is_err());
}

#[test]
fn response_fields_cannot_be_applied() {
    let res=ParsedResponse::parse(b"HTTP/1.1 200 OK\r\nSet-Cookie: id=a; Path=/\r\nSet-Cookie: id=b; Secure\r\nContent-Type: application/json\r\n\r\n{\"ok\":true}").unwrap();
    let fields = inspect_response(&res);
    assert_eq!(
        fields
            .iter()
            .filter(|f| f.kind == SetCookie)
            .map(|f| f.value.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert_eq!(fields.last().unwrap().name, "/ok");
    for f in fields {
        assert_eq!(apply_raw_edit(b"", &f, "x"), Err(EditError::ReadOnly));
    }
}

#[test]
fn invalid_inputs_and_header_injection() {
    for raw in [
        b"POST / HTTP/1.1\nContent-Type: application/json\n\n{".as_slice(),
        b"POST / HTTP/1.1\nContent-Encoding: gzip\n\n{\"x\":1}",
        b"POST / HTTP/1.1\nTransfer-Encoding: chunked\n\n{\"x\":1}",
    ] {
        assert!(!inspect_raw(raw).unwrap().iter().any(|f| f.kind == Json));
    }
    let raw = b"GET / HTTP/1.1\r\nX: abc\r\nCookie: a=b\r\n\r\n";
    assert!(apply_raw_edit(raw, &find(raw, Header, "X"), "a\r\nZ: b").is_err());
    assert!(apply_raw_edit(raw, &find(raw, Cookie, "a"), "z; b=2").is_err());
    let mut field = find(raw, Header, "X");
    field.range = 0..usize::MAX;
    assert_eq!(apply_raw_edit(raw, &field, "x"), Err(EditError::StaleField));
}
