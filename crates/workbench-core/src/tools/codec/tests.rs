use super::{
    Format::*,
    Operation::{Decode, Encode},
    *,
};
fn encode(f: Format, bytes: &[u8]) -> Vec<u8> {
    Encode(f).apply(bytes, None).unwrap()
}

fn decode(f: Format, bytes: &[u8]) -> Vec<u8> {
    Decode(f).apply(bytes, None).unwrap()
}

#[test]
fn binary_roundtrips() {
    let bytes: Vec<_> = (0..=255).cycle().take(40000).collect();
    for f in [
        Url(UrlMode::Full),
        Url(UrlMode::Component),
        Url(UrlMode::All),
        Base32 { padded: true },
        Base32 { padded: false },
        Base64 {
            url_safe: true,
            padded: false,
        },
        Base64 {
            url_safe: false,
            padded: true,
        },
        Hex {
            separator: Some(b':'),
        },
        ByteEscape,
        Octal,
        Binary,
        Gzip,
        Zlib,
        Deflate,
        QuotedPrintable,
    ] {
        assert_eq!(decode(f, &encode(f, &bytes)), bytes, "{f:?}");
    }
}

#[test]
fn rfc4648() {
    assert_eq!(
        encode(Base32 { padded: true }, b"foobar"),
        b"MZXW6YTBOI======"
    );
    assert_eq!(
        encode(
            Base64 {
                url_safe: false,
                padded: true
            },
            b"foob"
        ),
        b"Zm9vYg=="
    );
    assert_eq!(
        encode(
            Base64 {
                url_safe: true,
                padded: false
            },
            &[251, 255]
        ),
        b"-_8"
    );
}

#[test]
fn entities_and_surrogates() {
    for f in [
        Html(Entity::Named),
        Html(Entity::Decimal),
        Html(Entity::Hex),
        UnicodeEscape,
    ] {
        let text = "a<&©😀 €";
        assert_eq!(decode(f, &encode(f, text.as_bytes())), text.as_bytes());
    }
    assert_eq!(
        decode(Html(Entity::Named), b"&copy;&euro;&#x1f600;"),
        "©€😀".as_bytes()
    );
    assert_eq!(encode(UnicodeEscape, "😀".as_bytes()), b"\\uD83D\\uDE00");
    assert!(Decode(UnicodeEscape).apply(b"\\uD800", None).is_err());
}

#[test]
fn url_modes() {
    assert_eq!(encode(Url(UrlMode::Full), b"/a?b= "), b"/a?b=%20");
    assert_eq!(
        encode(Url(UrlMode::Component), b"/a?b= "),
        b"%2Fa%3Fb%3D%20"
    );
    assert_eq!(encode(Url(UrlMode::All), b"/a"), b"%2F%61");
}

#[test]
fn hashes_and_rfc4231() {
    for (op, input, expected) in [
        (
            Operation::Hmac(Hash::Sha256),
            &b"Hi There"[..],
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
        ),
        (
            Operation::Hash(Hash::Md5),
            b"abc",
            "900150983cd24fb0d6963f7d28e17f72",
        ),
        (
            Operation::Hash(Hash::Sha1),
            b"abc",
            "a9993e364706816aba3e25717850c26c9cd0d89d",
        ),
        (Operation::Crc32, b"123456789", "cbf43926"),
    ] {
        let p = Pipeline(vec![op, Encode(Hex { separator: None })]);
        assert_eq!(
            p.run(input, Some(&[11; 20])).unwrap().text().unwrap(),
            expected
        );
        assert!(!op.reversible());
    }
}

#[test]
fn errors_have_locations() {
    let p = Pipeline(vec![Operation::Upper, Decode(Url(UrlMode::All))]);
    let e = p.run(b"a%4z", None).unwrap_err();
    assert_eq!(e.step, 1);
    assert!(matches!(e.source, Error::Invalid { offset: 3, .. }));
    for f in [Deflate, Zlib, Gzip] {
        let mut b = encode(f, b"hello");
        b.pop();
        assert!(Decode(f).apply(&b, None).is_err());
    }
}

#[test]
fn nested_smart_decode() {
    let t = smart_decode(b"U0dWc2JHOD0%3D", 10).unwrap();
    assert_eq!(t.steps.len(), 3);
    assert_eq!(t.output.0, b"Hello");
    assert!(
        smart_decode(b"ordinary words", 12)
            .unwrap()
            .steps
            .is_empty()
    );
}

#[test]
fn controls_and_qp() {
    assert_eq!(decode(QuotedPrintable, b"a=20b=\r\n=3D"), b"a b=");
    assert_eq!(Operation::Rot13.apply(b"Hello", None).unwrap(), b"Uryyb");
    assert_eq!(
        Operation::Lower.apply("É".as_bytes(), None).unwrap(),
        "é".as_bytes()
    );
    assert!(Operation::Upper.apply(&[255], None).is_err());
}

#[test]
fn compression_limit_and_trailing_data() {
    let mut writer = ZlibEncoder::new(Vec::new(), Compression::fast());
    writer.write_all(&vec![0; MAX_BYTES + 1]).unwrap();
    let packed = writer.finish().unwrap();
    assert_eq!(Decode(Zlib).apply(&packed, None), Err(Error::Limit));
    assert_eq!(smart_decode(&packed, 2), Err(Error::Limit));
    let mut extra = encode(Deflate, b"abc");
    extra.extend_from_slice(b"garbage");
    assert!(Decode(Deflate).apply(&extra, None).is_err());
}

#[test]
fn pipeline_serde_and_text_reversal() {
    let p = Pipeline(vec![
        Operation::ReverseText,
        Encode(Base32 { padded: false }),
        Decode(Base32 { padded: false }),
    ]);
    let restored: Pipeline = serde_json::from_slice(&serde_json::to_vec(&p).unwrap()).unwrap();
    assert_eq!(
        restored
            .run("α😀".as_bytes(), None)
            .unwrap()
            .text()
            .unwrap(),
        "😀α"
    );
    assert!(p.0.iter().all(|op| !op.lossy()));
    assert_eq!(
        Operation::Hmac(Hash::Md5).apply(b"", None),
        Err(Error::MissingKey)
    );
}
