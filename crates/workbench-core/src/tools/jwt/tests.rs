use super::{Algorithm::*, *};
const SAMPLE: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIiwiaWF0IjoxNTE2MjM5MDIyfQ.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";

#[test]
fn jwt_io() {
    let t = parse(SAMPLE).unwrap();
    assert_eq!(t.raw.join("."), SAMPLE);
    assert!(
        t.pretty_payload()
            .unwrap()
            .contains("\n  \"name\": \"John Doe\"")
    );
    assert_eq!(t.times().iat.as_deref(), Some("2018-01-18T01:30:22Z"));
    let key = Key::Secret(b"your-256-bit-secret");
    t.verify(HS256, key).unwrap();
    assert_eq!(t.sign(HS256, key).unwrap(), SAMPLE);
    assert_eq!(t.verify(HS384, key), Err(Error::Algorithm));
    assert_eq!(
        t.verify(HS256, Key::Secret(b"wrong")),
        Err(Error::Signature)
    );
}

#[test]
fn edits_and_hmac() {
    let mut t = parse(SAMPLE).unwrap();
    t.edit_payload(r#"{"exp":0,"nbf":0.5,"iat":1e300}"#)
        .unwrap();
    t.set_header("kid", Some("primary".into())).unwrap();
    assert_eq!(t.times().exp.as_deref(), Some("1970-01-01T00:00:00Z"));
    assert_eq!(t.times().nbf.as_deref(), Some("1970-01-01T00:00:00.5Z"));
    assert_eq!(t.times().iat, None);
    let key = Key::Secret(&[0x42; 64]);
    assert_eq!(t.verify(HS256, key), Err(Error::Edited));
    for alg in [HS256, HS384, HS512] {
        let new = parse(&t.sign(alg, key).unwrap()).unwrap();
        assert_eq!(new.header["kid"], "primary");
        new.verify(alg, key).unwrap();
    }
}

#[test]
fn rejects_malformed_and_unsigned() {
    for input in [
        "",
        "a.b",
        "..",
        "e30.e30.b!",
        "e30.e30..",
        "e30.W10.",
        "💡.e30.",
    ] {
        assert!(parse(input).is_err())
    }
    let mut t = parse("e30.e30.").unwrap();
    assert!(t.is_unsigned());
    assert!(t.verify(HS256, Key::Secret(b"s")).is_err());
    assert_eq!(t.sign(HS256, Key::Pem("x")), Err(Error::Key));
    assert_eq!(
        t.sign(HS256, Key::Secret(b"-----BEGIN PUBLIC KEY-----")),
        Err(Error::Key)
    );
    t.edit_header(r#"{"crit":["x"]}"#).unwrap();
    assert_eq!(t.sign(HS256, Key::Secret(b"s")), Err(Error::Unsupported));
}

#[test]
fn ec_fixed_width_jose() {
    for (alg, curve, len) in [
        (ES256, &rcgen::PKCS_ECDSA_P256_SHA256, 64),
        (ES384, &rcgen::PKCS_ECDSA_P384_SHA384, 96),
    ] {
        let pair = rcgen::KeyPair::generate_for(curve).unwrap();
        let signed = parse(SAMPLE)
            .unwrap()
            .sign(alg, Key::Pem(&pair.serialize_pem()))
            .unwrap();
        let t = parse(&signed).unwrap();
        assert_eq!(decode(&t.raw[2], 2).unwrap().len(), len);
        t.verify(alg, Key::Pem(&pair.public_key_pem())).unwrap();
        assert!(t.verify(alg, Key::Pem(&pair.serialize_pem())).is_err());
    }
}

#[test]
fn rsa_pkcs1_and_pss() {
    // Disposable test material generated for this fixture, never used outside unit tests.
    let der = include_bytes!("test-rsa.pk8");
    let pair = ring::signature::RsaKeyPair::from_pkcs8(der).unwrap();
    let private = pem::encode(&pem::Pem::new("PRIVATE KEY", der.to_vec()));
    let public = pem::encode(&pem::Pem::new("RSA PUBLIC KEY", pair.public().as_ref()));
    for alg in [RS256, RS384, RS512, PS256] {
        let compact = parse(SAMPLE)
            .unwrap()
            .sign(alg, Key::Pem(&private))
            .unwrap();
        parse(&compact)
            .unwrap()
            .verify(alg, Key::Pem(&public))
            .unwrap();
    }
}

#[test]
fn malformed_segments_are_rejected_without_panics() {
    for s in ["=", "===", "😃", "a", "+////", "!", "_", "."] {
        for index in 0..3 {
            let mut segments = ["e30", "e30", "YQ"];
            segments[index] = s;
            assert!(parse(&segments.join(".")).is_err());
        }
    }
    let nested = format!("{}0{}", "[".repeat(1000), "]".repeat(1000));
    assert!(parse(&format!("e30.{}.", B64.encode(nested.as_bytes()))).is_err());
    assert_eq!(parse(&"a".repeat(MAX_BYTES + 1)), Err(Error::Limit));
}
