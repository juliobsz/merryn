use super::{
    Algorithm::{self, *},
    Error, Key,
};
use ring::{hmac, rand::SystemRandom, signature as sig};
use x509_parser::prelude::{FromDer, SubjectPublicKeyInfo};

fn symmetric(alg: Algorithm, key: Key<'_>) -> Result<hmac::Key, Error> {
    let Key::Secret(secret) = key else {
        return Err(Error::Key);
    };
    if secret.is_empty() || secret.windows(11).any(|s| s == b"-----BEGIN ") {
        return Err(Error::Key);
    }
    let hash = match alg {
        HS256 => hmac::HMAC_SHA256,
        HS384 => hmac::HMAC_SHA384,
        HS512 => hmac::HMAC_SHA512,
        _ => return Err(Error::Key),
    };
    Ok(hmac::Key::new(hash, secret))
}

fn pem_key(key: Key<'_>) -> Result<pem::Pem, Error> {
    let Key::Pem(text) = key else {
        return Err(Error::Key);
    };
    if text.len() > 64 * 1024 {
        return Err(Error::Key);
    }
    pem::parse(text).map_err(|_| Error::Key)
}

pub(super) fn sign(alg: Algorithm, key: Key<'_>, input: &[u8]) -> Result<Vec<u8>, Error> {
    let rng = SystemRandom::new();
    let padding: &dyn sig::RsaEncoding = match alg {
        HS256 | HS384 | HS512 => {
            return Ok(hmac::sign(&symmetric(alg, key)?, input).as_ref().to_vec());
        }
        ES256 | ES384 => {
            let p = pem_key(key)?;
            if p.tag() != "PRIVATE KEY" {
                return Err(Error::Key);
            }
            let curve = if alg == ES256 {
                &sig::ECDSA_P256_SHA256_FIXED_SIGNING
            } else {
                &sig::ECDSA_P384_SHA384_FIXED_SIGNING
            };
            let pair =
                sig::EcdsaKeyPair::from_pkcs8(curve, p.contents(), &rng).map_err(|_| Error::Key)?;
            return Ok(pair
                .sign(&rng, input)
                .map_err(|_| Error::Signing)?
                .as_ref()
                .to_vec());
        }
        RS256 => &sig::RSA_PKCS1_SHA256,
        RS384 => &sig::RSA_PKCS1_SHA384,
        RS512 => &sig::RSA_PKCS1_SHA512,
        PS256 => &sig::RSA_PSS_SHA256,
    };
    let p = pem_key(key)?;
    let pair = match p.tag() {
        "PRIVATE KEY" => sig::RsaKeyPair::from_pkcs8(p.contents()),
        "RSA PRIVATE KEY" => sig::RsaKeyPair::from_der(p.contents()),
        _ => return Err(Error::Key),
    }
    .map_err(|_| Error::Key)?;
    let mut out = vec![0; pair.public().modulus_len()];
    pair.sign(padding, &rng, input, &mut out)
        .map_err(|_| Error::Signing)?;
    Ok(out)
}

pub(super) fn verify(
    alg: Algorithm,
    key: Key<'_>,
    input: &[u8],
    signature: &[u8],
) -> Result<(), Error> {
    let verifier: &dyn sig::VerificationAlgorithm = match alg {
        HS256 | HS384 | HS512 => {
            return hmac::verify(&symmetric(alg, key)?, input, signature)
                .map_err(|_| Error::Signature);
        }
        ES256 => &sig::ECDSA_P256_SHA256_FIXED,
        ES384 => &sig::ECDSA_P384_SHA384_FIXED,
        RS256 => &sig::RSA_PKCS1_2048_8192_SHA256,
        RS384 => &sig::RSA_PKCS1_2048_8192_SHA384,
        RS512 => &sig::RSA_PKCS1_2048_8192_SHA512,
        PS256 => &sig::RSA_PSS_2048_8192_SHA256,
    };
    let p = pem_key(key)?;
    let ec = matches!(alg, ES256 | ES384);
    let bytes = match p.tag() {
        "RSA PUBLIC KEY" if !ec => p.into_contents(),
        "PUBLIC KEY" => {
            let (tail, spki) =
                SubjectPublicKeyInfo::from_der(p.contents()).map_err(|_| Error::Key)?;
            let oid = if ec {
                "1.2.840.10045.2.1"
            } else {
                "1.2.840.113549.1.1.1"
            };
            if !tail.is_empty()
                || spki.subject_public_key.unused_bits != 0
                || spki.algorithm.algorithm.to_id_string() != oid
            {
                return Err(Error::Key);
            }
            spki.subject_public_key.data.into_owned()
        }
        _ => return Err(Error::Key),
    };
    sig::UnparsedPublicKey::new(verifier, bytes)
        .verify(input, signature)
        .map_err(|_| Error::Signature)
}
