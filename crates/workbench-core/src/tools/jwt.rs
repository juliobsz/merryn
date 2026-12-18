//! Compact JWS editor for JSON claims. Parsing is untrusted inspection.
//! Verification pins a caller-selected algorithm and key, verifies the original
//! signing input, and never fetches key URLs. Check issuer, audience and time
//! constraints separately before trusting claims. Keys are never serialized.

use data_encoding::BASE64URL_NOPAD as B64;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
mod crypto;
#[cfg(test)]
mod tests;

pub const MAX_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Algorithm {
    HS256,
    HS384,
    HS512,
    RS256,
    RS384,
    RS512,
    PS256,
    ES256,
    ES384,
}

impl Algorithm {
    pub fn name(self) -> &'static str {
        match self {
            Self::HS256 => "HS256",
            Self::HS384 => "HS384",
            Self::HS512 => "HS512",
            Self::RS256 => "RS256",
            Self::RS384 => "RS384",
            Self::RS512 => "RS512",
            Self::PS256 => "PS256",
            Self::ES256 => "ES256",
            Self::ES384 => "ES384",
        }
    }
}

/// Symmetric secret, or PEM private (sign) / public (verify) key. Private
/// keys use PKCS#8 or RSA PKCS#1. Public keys use SPKI or RSA PKCS#1.
#[derive(Clone, Copy)]
pub enum Key<'a> {
    Secret(&'a [u8]),
    Pem(&'a str),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum Error {
    #[error("expected three compact JWS segments")]
    Segments,
    #[error("JWT exceeds size limit")]
    Limit,
    #[error("invalid base64url in segment {segment} at byte {offset}")]
    Encoding { segment: usize, offset: usize },
    #[error("invalid JSON: {0}")]
    Json(String),
    #[error("header and claims must be JSON objects")]
    Object,
    #[error("unsupported critical or unencoded JWS header")]
    Unsupported,
    #[error("unexpected or missing signature algorithm")]
    Algorithm,
    #[error("missing or invalid signature")]
    Signature,
    #[error("invalid or incompatible key")]
    Key,
    #[error("could not create signature")]
    Signing,
    #[error("edited token must be signed before verification")]
    Edited,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Token {
    /// Original protected header, payload and signature (base64url).
    pub raw: [String; 3],
    pub header: Value,
    pub payload: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Times {
    pub exp: Option<String>,
    pub nbf: Option<String>,
    pub iat: Option<String>,
}

fn decode(s: &str, segment: usize) -> Result<Vec<u8>, Error> {
    if s.len() > MAX_BYTES {
        return Err(Error::Limit);
    }
    B64.decode(s.as_bytes()).map_err(|e| Error::Encoding {
        segment,
        offset: e.position,
    })
}

fn json(e: serde_json::Error) -> Error {
    Error::Json(e.to_string())
}

fn object(data: &[u8]) -> Result<Value, Error> {
    if data.len() > MAX_BYTES {
        return Err(Error::Limit);
    }
    let v: Value = serde_json::from_slice(data).map_err(json)?;
    if v.is_object() {
        Ok(v)
    } else {
        Err(Error::Object)
    }
}

/// Inspect a compact JWT without trusting its contents. Segment indices in
/// errors are zero-based. An empty signature is visible via [Token::is_unsigned].
pub fn parse(compact: &str) -> Result<Token, Error> {
    if compact.len() > MAX_BYTES {
        return Err(Error::Limit);
    }
    let mut parts = compact.split('.');
    let (Some(h), Some(p), Some(s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Error::Segments);
    };
    let header = object(&decode(h, 0)?)?;
    let payload = object(&decode(p, 1)?)?;
    decode(s, 2)?;
    Ok(Token {
        raw: [h.into(), p.into(), s.into()],
        header,
        payload,
    })
}

fn supported(header: &Value) -> Result<(), Error> {
    if header.get("crit").is_some() || header.get("b64").is_some_and(|v| v != true) {
        return Err(Error::Unsupported);
    }
    Ok(())
}

impl Token {
    pub fn pretty_header(&self) -> Result<String, Error> {
        super::convert::pretty_json(&self.header).map_err(|_| Error::Limit)
    }

    pub fn pretty_payload(&self) -> Result<String, Error> {
        super::convert::pretty_json(&self.payload).map_err(|_| Error::Limit)
    }

    pub fn edit_header(&mut self, text: &str) -> Result<(), Error> {
        self.header = object(text.as_bytes())?;
        Ok(())
    }

    pub fn edit_payload(&mut self, text: &str) -> Result<(), Error> {
        self.payload = object(text.as_bytes())?;
        Ok(())
    }

    /// Edit or remove metadata, including kid and jku. URLs remain inert.
    pub fn set_header(&mut self, name: &str, value: Option<Value>) -> Result<(), Error> {
        let fields = self.header.as_object_mut().ok_or(Error::Object)?;
        if let Some(v) = value {
            fields.insert(name.into(), v);
        } else {
            fields.remove(name);
        }
        Ok(())
    }

    /// UTC RFC 3339. Missing, invalid and out-of-range NumericDates return None.
    pub fn times(&self) -> Times {
        let date = |field: &str| {
            let value = self.payload.get(field)?;
            let t = if let Some(sec) = value.as_i64() {
                OffsetDateTime::from_unix_timestamp(sec).ok()?
            } else {
                OffsetDateTime::from_unix_timestamp_nanos((value.as_f64()? * 1e9) as i128).ok()?
            };
            t.format(&Rfc3339).ok()
        };
        Times {
            exp: date("exp"),
            iat: date("iat"),
            nbf: date("nbf"),
        }
    }

    pub fn is_unsigned(&self) -> bool {
        self.raw[2].is_empty()
            || self
                .header
                .get("alg")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("none"))
    }
    // Preserve whitespace, member order and number spelling in unchanged segments.
    fn encoded(&self, index: usize, value: &Value) -> Result<String, Error> {
        let raw = &self.raw[index];
        if decode(raw, index).and_then(|bytes| object(&bytes)).as_ref() == Ok(value) {
            return Ok(raw.clone());
        }
        Ok(B64.encode(&serde_json::to_vec(value).map_err(json)?))
    }

    /// Return a fresh compact JWS. Editing does not mutate the source segments.
    pub fn sign(&self, algorithm: Algorithm, key: Key<'_>) -> Result<String, Error> {
        let mut h = self.header.clone();
        h.as_object_mut()
            .ok_or(Error::Object)?
            .insert("alg".into(), algorithm.name().into());
        if !self.payload.is_object() {
            return Err(Error::Object);
        }
        supported(&h)?;
        let input = format!(
            "{}.{}",
            self.encoded(0, &h)?,
            self.encoded(1, &self.payload)?
        );
        if input.len() > MAX_BYTES {
            return Err(Error::Limit);
        }
        let sig = crypto::sign(algorithm, key, input.as_bytes())?;
        let token = format!("{input}.{}", B64.encode(&sig));
        if token.len() > MAX_BYTES {
            return Err(Error::Limit);
        }
        Ok(token)
    }

    /// Signature only. Refuses stale edits and unsigned or mismatched algorithms.
    pub fn verify(&self, expected: Algorithm, key: Key<'_>) -> Result<(), Error> {
        let [h, p, s] = &self.raw;
        if h.len().saturating_add(p.len()).saturating_add(s.len()) > MAX_BYTES - 2 {
            return Err(Error::Limit);
        }
        if self.header != object(&decode(h, 0)?)? || self.payload != object(&decode(p, 1)?)? {
            return Err(Error::Edited);
        }
        supported(&self.header)?;
        if self.header.get("alg").and_then(Value::as_str) != Some(expected.name()) {
            return Err(Error::Algorithm);
        }
        if s.is_empty() {
            return Err(Error::Signature);
        }
        crypto::verify(expected, key, format!("{h}.{p}").as_bytes(), &decode(s, 2)?)
    }
}
