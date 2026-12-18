use super::{
    Entity, Error,
    Format::{self, *},
    MAX_BYTES, Operation, Output, UrlMode,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Detection {
    pub format: Format,
    /// Heuristic score in [0,1], not a probability.
    pub confidence: f32,
    pub before: usize,
    pub after: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Trace {
    pub steps: Vec<Detection>,
    pub output: Output,
}

fn candidates(b: &[u8]) -> Vec<(Format, f32)> {
    let mut list = Vec::new();
    if b.starts_with(&[31, 139]) {
        list.push((Gzip, 1.0))
    }
    if b.len() >= 2 && b[0] & 15 == 8 && u16::from_be_bytes([b[0], b[1]]).is_multiple_of(31) {
        list.push((Zlib, 0.98))
    }
    if !b.is_ascii() && std::str::from_utf8(b).is_err() {
        return list;
    }
    if b.windows(2).any(|s| s == b"\\x") {
        list.push((ByteEscape, 0.97))
    }
    if b.windows(2).any(|s| s == b"\\u") {
        list.push((UnicodeEscape, 0.97))
    }
    if b.contains(&b'%') {
        list.push((Url(UrlMode::Component), 0.95))
    }
    if b.contains(&b'&') && b.contains(&b';') {
        list.push((Html(Entity::Named), 0.95))
    }
    if b.contains(&b'=') {
        list.push((QuotedPrintable, 0.86))
    }
    if b.len() >= 8 && b.iter().all(|c| b"01 \r\n\t".contains(c)) {
        list.push((Binary, 0.85))
    }
    if b.len() >= 7 && b.contains(&b' ') && b.split(|c| *c == b' ').all(|s| s.len() == 3) {
        list.push((Octal, 0.8))
    }
    if b.len() >= 4
        && b.iter()
            .all(|c| c.is_ascii_hexdigit() || b" :-,\t\r\n".contains(c))
    {
        list.push((Hex { separator: None }, 0.8))
    }
    if b.len() >= 4 {
        let padded = b.ends_with(b"=");
        if b.len() >= 8
            && b.iter()
                .all(|c| c.is_ascii_uppercase() || b"234567=".contains(c))
        {
            list.push((Base32 { padded }, 0.76))
        }
        let url_safe = b.contains(&b'_') || b.contains(&b'-');
        list.push((
            Base64 { url_safe, padded },
            if padded { 0.87 } else { 0.68 },
        ))
    }
    list
}

/// Up to 16 layers. Ambiguous radix encodings must yield readable text or
/// a recognized compressed stream. Raw DEFLATE has no reliable magic bytes.
pub fn smart_decode(input: &[u8], depth: usize) -> Result<Trace, Error> {
    if input.len() > MAX_BYTES {
        return Err(Error::Limit);
    }
    let mut current = input.to_vec();
    let mut steps = Vec::new();
    for _ in 0..depth.min(16) {
        let mut found = false;
        for (format, confidence) in candidates(&current) {
            let next = match Operation::Decode(format).apply(&current, None) {
                Ok(bytes) if bytes != current => bytes,
                Err(Error::Limit) => return Err(Error::Limit),
                _ => continue,
            };
            if confidence < 0.9
                && !(std::str::from_utf8(&next)
                    .is_ok_and(|s| s.chars().all(|c| !c.is_control() || c.is_whitespace()))
                    || next.starts_with(&[31, 139])
                    || next.starts_with(&[120])
                        && next.get(1).is_some_and(|c| matches!(c, 1 | 94 | 156 | 218)))
            {
                continue;
            }
            steps.push(Detection {
                format,
                confidence,
                before: current.len(),
                after: next.len(),
            });
            current = next;
            found = true;
            break;
        }
        if !found {
            break;
        }
    }
    Ok(Trace {
        steps,
        output: Output(current),
    })
}
