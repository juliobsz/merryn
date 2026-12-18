//! Byte-oriented Decoder pipelines. Digests are raw bytes (append Hex for display).
//! Text transforms reject invalid UTF-8. Offsets and pipeline indices are zero-based.
//! HMAC keys are supplied at runtime so saved pipelines don't contain secrets.

use data_encoding as data;
use flate2::{
    Compression,
    read::MultiGzDecoder,
    write::{DeflateEncoder, GzEncoder, ZlibEncoder},
};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::{
    borrow::Cow,
    io::{Read, Write},
};

mod smart;
mod text;
pub use smart::{Detection, Trace, smart_decode};

pub const MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum Error {
    #[error("invalid {format} at byte {offset}")]
    Invalid { format: String, offset: usize },
    #[error("compression error: {0}")]
    Compression(String),
    #[error("input or output exceeds Decoder limit")]
    Limit,
    #[error("HMAC needs a key")]
    MissingKey,
}

fn invalid(format: &str, offset: usize) -> Error {
    Error::Invalid {
        format: format.into(),
        offset,
    }
}

fn utf8(input: &[u8]) -> Result<&str, Error> {
    std::str::from_utf8(input).map_err(|e| invalid("UTF-8", e.valid_up_to()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UrlMode {
    Component,
    Full,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Entity {
    Named,
    Decimal,
    Hex,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Hash {
    Md5,
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Format {
    Url(UrlMode),
    Html(Entity),
    Base64 {
        url_safe: bool,
        padded: bool,
    },
    Base32 {
        padded: bool,
    },
    /// Non-hex ASCII separator between bytes. With None, decoding also
    /// accepts whitespace, colons, commas and hyphens.
    Hex {
        separator: Option<u8>,
    },
    ByteEscape,
    UnicodeEscape,
    Octal,
    Binary,
    Gzip,
    Deflate,
    Zlib,
    QuotedPrintable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Operation {
    Encode(Format),
    Decode(Format),
    Rot13,
    ReverseBytes,
    /// Reverse Unicode scalar values, preserving valid UTF-8.
    ReverseText,
    Upper,
    Lower,
    Hash(Hash),
    Crc32,
    Hmac(Hash),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pipeline(pub Vec<Operation>);
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("step {step}: {source}")]
pub struct PipelineError {
    pub step: usize,
    pub source: Error,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output(pub Vec<u8>);
impl Output {
    pub fn text(&self) -> Result<&str, Error> {
        utf8(&self.0)
    }

    pub fn text_lossy(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.0)
    }
}

impl Pipeline {
    /// Use the same optional key for every HMAC in the pipeline.
    pub fn run(&self, input: &[u8], hmac_key: Option<&[u8]>) -> Result<Output, PipelineError> {
        if input.len() > MAX_BYTES {
            return Err(PipelineError {
                step: 0,
                source: Error::Limit,
            });
        }
        let mut bytes = Cow::Borrowed(input);
        for (step, op) in self.0.iter().enumerate() {
            bytes = Cow::Owned(
                op.apply(&bytes, hmac_key)
                    .map_err(|source| PipelineError { step, source })?,
            );
        }
        Ok(Output(bytes.into_owned()))
    }
}

impl Operation {
    /// Whether a matching inverse exists for canonical encodings. Decoding can
    /// normalize spelling, separators, or compressor settings on re-encoding.
    pub fn reversible(self) -> bool {
        matches!(
            self,
            Self::Encode(_)
                | Self::Decode(_)
                | Self::Rot13
                | Self::ReverseBytes
                | Self::ReverseText
        )
    }

    pub fn lossy(self) -> bool {
        !self.reversible()
    }

    pub fn apply(self, input: &[u8], key: Option<&[u8]>) -> Result<Vec<u8>, Error> {
        if input.len() > MAX_BYTES {
            return Err(Error::Limit);
        }
        let bytes = match self {
            Self::Encode(f) => f.transform(input, true)?,
            Self::Decode(f) => f.transform(input, false)?,
            Self::Rot13 => input
                .iter()
                .map(|&b| match b {
                    b'a'..=b'm' | b'A'..=b'M' => b + 13,
                    b'n'..=b'z' | b'N'..=b'Z' => b - 13,
                    _ => b,
                })
                .collect(),
            Self::ReverseBytes => input.iter().rev().copied().collect(),
            Self::ReverseText => utf8(input)?.chars().rev().collect::<String>().into_bytes(),
            Self::Upper => utf8(input)?.to_uppercase().into_bytes(),
            Self::Lower => utf8(input)?.to_lowercase().into_bytes(),
            Self::Crc32 => crc32fast::hash(input).to_be_bytes().to_vec(),
            Self::Hash(h) => h.digest(input, None)?,
            Self::Hmac(h) => h.digest(input, Some(key.ok_or(Error::MissingKey)?))?,
        };
        if bytes.len() > MAX_BYTES {
            Err(Error::Limit)
        } else {
            Ok(bytes)
        }
    }
}

impl Hash {
    fn digest(self, input: &[u8], key: Option<&[u8]>) -> Result<Vec<u8>, Error> {
        use hmac::{Hmac, KeyInit, Mac};
        macro_rules! hash {
            ($ty:ty) => {
                if let Some(key) = key {
                    let mut mac =
                        Hmac::<$ty>::new_from_slice(key).map_err(|_| Error::MissingKey)?;
                    mac.update(input);
                    mac.finalize().into_bytes().to_vec()
                } else {
                    <$ty>::digest(input).to_vec()
                }
            };
        }
        Ok(match self {
            Self::Md5 => hash!(md5::Md5),
            Self::Sha1 => hash!(sha1::Sha1),
            Self::Sha224 => hash!(sha2::Sha224),
            Self::Sha256 => hash!(sha2::Sha256),
            Self::Sha384 => hash!(sha2::Sha384),
            Self::Sha512 => hash!(sha2::Sha512),
        })
    }
}

impl Format {
    fn transform(self, input: &[u8], encode: bool) -> Result<Vec<u8>, Error> {
        use Format::*;
        let encoding = match self {
            Base64 {
                url_safe: true,
                padded: true,
            } => data::BASE64URL,
            Base64 {
                url_safe: true,
                padded: false,
            } => data::BASE64URL_NOPAD,
            Base64 {
                url_safe: false,
                padded: true,
            } => data::BASE64,
            Base64 {
                url_safe: false,
                padded: false,
            } => data::BASE64_NOPAD,
            Base32 { padded: true } => data::BASE32,
            Base32 { padded: false } => data::BASE32_NOPAD,
            Gzip | Deflate | Zlib => return compress(self, input, encode),
            _ => return text::transform(self, input, encode),
        };
        if encode {
            Ok(encoding.encode(input).into_bytes())
        } else {
            encoding
                .decode(input)
                .map_err(|e| invalid(&format!("{self:?} ({})", e.kind), e.position))
        }
    }
}

fn compress(format: Format, input: &[u8], encode: bool) -> Result<Vec<u8>, Error> {
    let io = |e: std::io::Error| Error::Compression(e.to_string());
    macro_rules! encode {
        ($encoder:ident) => {{
            let mut writer = $encoder::new(Vec::new(), Compression::default());
            writer.write_all(input).map_err(io)?;
            writer.finish().map_err(io)
        }};
    }
    if encode {
        return match format {
            Format::Gzip => encode!(GzEncoder),
            Format::Zlib => encode!(ZlibEncoder),
            _ => encode!(DeflateEncoder),
        };
    }
    let mut out = Vec::new();
    if format == Format::Gzip {
        MultiGzDecoder::new(input)
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut out)
            .map_err(io)?;
        return Ok(out);
    }
    // Read adapters can accept a truncated stream as EOF. Require StreamEnd.
    let mut decoder = flate2::Decompress::new(format == Format::Zlib);
    let mut block = [0; 16384];
    loop {
        let start = decoder.total_in() as usize;
        let before = decoder.total_out();
        let status = decoder
            .decompress(&input[start..], &mut block, flate2::FlushDecompress::None)
            .map_err(|_| invalid("compressed stream", start))?;
        let n = (decoder.total_out() - before) as usize;
        if out.len() + n > MAX_BYTES {
            return Err(Error::Limit);
        }
        out.extend_from_slice(&block[..n]);
        let end = decoder.total_in() as usize;
        if status == flate2::Status::StreamEnd {
            return if end == input.len() {
                Ok(out)
            } else {
                Err(invalid("trailing bytes", end))
            };
        }
        if n == 0 && start == end {
            return Err(invalid("truncated stream", end));
        }
    }
}

#[cfg(test)]
mod tests;
