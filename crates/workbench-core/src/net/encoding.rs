//! `Content-Encoding` decoding for viewing and rewriting bodies. Captured
//! bytes stay stored as received; tools decode a copy when they need text.

use std::io::Read;

use super::message::HeaderList;

/// Largest decoded body, so a small compressed one cannot exhaust memory.
pub const MAX_DECODED: usize = 32 * 1024 * 1024;

/// A decoded body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub bytes: Vec<u8>,
    /// False when the input or [`MAX_DECODED`] ended the body early.
    pub complete: bool,
}

fn read(mut reader: impl Read, room: usize) -> Decoded {
    let mut bytes = Vec::new();
    let mut chunk = [0; 16 * 1024];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => {
                return Decoded {
                    bytes,
                    complete: true,
                };
            }
            Ok(n) if bytes.len() + n > room => {
                bytes.extend_from_slice(&chunk[..room - bytes.len()]);
                break;
            }
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    Decoded {
        bytes,
        complete: false,
    }
}

/// A zstd body is any number of frames, some of them skippable metadata; the
/// decoder reads one at a time.
fn decode_zstd(mut body: &[u8]) -> Decoded {
    use ruzstd::decoding::StreamingDecoder;
    use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
    let mut out = Decoded {
        bytes: Vec::new(),
        complete: true,
    };
    while out.complete && !body.is_empty() {
        let room = MAX_DECODED - out.bytes.len();
        match StreamingDecoder::new(&mut body).map(|frame| read(frame, room)) {
            Ok(frame) => {
                out.bytes.extend(frame.bytes);
                out.complete = frame.complete;
            }
            Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame {
                length,
                ..
            })) => match body.get(length as usize..) {
                Some(rest) => body = rest,
                None => out.complete = false,
            },
            Err(_) => out.complete = false,
        }
    }
    out
}

fn decode_one(coding: &str, body: &[u8]) -> Option<Decoded> {
    Some(match coding {
        "gzip" | "x-gzip" => read(flate2::read::MultiGzDecoder::new(body), MAX_DECODED),
        // The registered coding is zlib, but some servers send raw deflate.
        "deflate" => {
            let zlib = read(flate2::read::ZlibDecoder::new(body), MAX_DECODED);
            if zlib.bytes.is_empty() && !zlib.complete {
                read(flate2::read::DeflateDecoder::new(body), MAX_DECODED)
            } else {
                zlib
            }
        }
        "br" => read(
            brotli_decompressor::Decompressor::new(body, 16 * 1024),
            MAX_DECODED,
        ),
        "zstd" => decode_zstd(body),
        _ => return None,
    })
}

/// Decodes `body` through every `Content-Encoding`, last applied first.
/// Returns `None` when there is nothing to decode, a coding is unknown or the
/// bytes do not start as declared. A cut body yields the part that decodes.
pub fn decode_body(headers: &HeaderList, body: &[u8]) -> Option<Decoded> {
    let codings: Vec<String> = headers
        .get_all("content-encoding")
        .flat_map(|v| v.split(','))
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty() && v != "identity")
        .collect();
    if codings.is_empty() || body.is_empty() {
        return None;
    }
    let mut out: Option<Decoded> = None;
    for coding in codings.iter().rev() {
        let input = out.as_ref().map_or(body, |d| &d.bytes);
        let next = decode_one(coding, input)?;
        if next.bytes.is_empty() && !next.complete {
            return None;
        }
        let complete = next.complete && out.as_ref().is_none_or(|d| d.complete);
        out = Some(Decoded { complete, ..next });
    }
    out
}

/// Replaces a completely decodable body and the headers that describe its
/// encoding. Returns whether anything was decoded.
pub fn decode_in_place(headers: &mut HeaderList, body: &mut Vec<u8>) -> bool {
    match decode_body(headers, body) {
        Some(decoded) if decoded.complete => {
            *body = decoded.bytes;
            headers.remove("content-encoding");
            if headers.get("content-length").is_some() {
                headers.set("Content-Length", body.len().to_string());
            }
            true
        }
        _ => false,
    }
}

/// Like [`decode_in_place`], and also keeps the part of a cut body that
/// decodes. Returns whether the body is whole, or `None` if left unchanged.
pub fn decode_available(headers: &mut HeaderList, body: &mut Vec<u8>) -> Option<bool> {
    let decoded = decode_body(headers, body)?;
    *body = decoded.bytes;
    headers.remove("content-encoding");
    Some(decoded.complete)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn headers(value: &str) -> HeaderList {
        HeaderList(vec![("Content-Encoding".into(), value.into())])
    }
    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }
    fn deflate(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::DeflateEncoder::new(Vec::new(), Default::default());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }
    fn zlib(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), Default::default());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn decodes_each_coding_and_stacks() {
        // `printf hello | brotli` and `printf hello | zstd`.
        let br = [0x0b, 0x02, 0x80, b'h', b'e', b'l', b'l', b'o', 0x03];
        let zstd = [
            0x28, 0xb5, 0x2f, 0xfd, 0x20, 0x05, 0x29, 0x00, 0x00, b'h', b'e', b'l', b'l', b'o',
        ];
        for (coding, body) in [
            ("gzip", gzip(b"hello")),
            ("X-GZIP", gzip(b"hello")),
            ("deflate", deflate(b"hello")),
            ("deflate", zlib(b"hello")),
            ("deflate, gzip", gzip(&zlib(b"hello"))),
            ("br", br.to_vec()),
            ("zstd", zstd.to_vec()),
        ] {
            let out = decode_body(&headers(coding), &body).expect(coding);
            assert_eq!(out.bytes, b"hello", "{coding}");
            assert!(out.complete, "{coding}");
        }
    }

    #[test]
    fn unknown_mislabelled_and_cut_bodies() {
        assert_eq!(decode_body(&headers("identity"), b"x"), None);
        assert_eq!(decode_body(&headers("aes128gcm"), b"x"), None);
        assert_eq!(decode_body(&headers("gzip"), b"plain text"), None);
        let text = "0123456789abcdef".repeat(4096);
        let whole = gzip(text.as_bytes());
        let cut = decode_body(&headers("gzip"), &whole[..whole.len() - 12]).unwrap();
        assert!(!cut.complete);
        assert!(text.as_bytes().starts_with(&cut.bytes));
    }

    #[test]
    fn decoded_size_is_bounded() {
        let bomb = gzip(&vec![0; MAX_DECODED + 1]);
        let out = decode_body(&headers("gzip"), &bomb).unwrap();
        assert_eq!(out.bytes.len(), MAX_DECODED);
        assert!(!out.complete);
    }

    #[test]
    fn in_place_updates_describing_headers() {
        let mut body = gzip(b"hello");
        let mut h = headers("gzip");
        h.append("Content-Length", body.len().to_string());
        assert!(decode_in_place(&mut h, &mut body));
        assert_eq!(
            (body.as_slice(), h.get("content-length")),
            (&b"hello"[..], Some("5"))
        );
        assert_eq!(h.get("content-encoding"), None);
    }

    #[test]
    fn zstd_bodies_may_hold_several_frames() {
        let frame = [
            0x28, 0xb5, 0x2f, 0xfd, 0x20, 0x05, 0x29, 0x00, 0x00, b'h', b'e', b'l', b'l', b'o',
        ];
        // A skippable frame: magic, length 2, two bytes.
        let skip = [0x50, 0x2a, 0x4d, 0x18, 2, 0, 0, 0, 9, 9];
        let body = [&frame[..], &skip, &frame].concat();
        let out = decode_body(&headers("zstd"), &body).unwrap();
        assert_eq!((&out.bytes[..], out.complete), (&b"hellohello"[..], true));
        let cut = decode_body(&headers("zstd"), &body[..body.len() - 3]).unwrap();
        assert!(cut.bytes.starts_with(b"hello") && !cut.complete);
    }
}
