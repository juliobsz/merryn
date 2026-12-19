//! Byte-preserving subset of Bash word parsing. No variable, command,
//! glob or file expansion.
use super::CurlError;

#[derive(Clone, Copy, PartialEq)]
enum Quote {
    Bare,
    Single,
    Double,
    Ansi,
}

fn error(position: usize, message: &str) -> CurlError {
    CurlError::Tokenize {
        position,
        message: message.into(),
    }
}

pub(super) fn tokenize(input: &str) -> Result<Vec<Vec<u8>>, CurlError> {
    use Quote::*;
    let src = input.as_bytes();
    let mut tokens = Vec::new();
    let mut word = None::<Vec<u8>>;
    let mut quote = Bare;
    let mut opened = 0;
    let mut i = 0;
    while i < src.len() {
        let c = src[i];
        i += 1;
        if quote == Bare && c.is_ascii_whitespace() {
            if let Some(w) = word.take() {
                tokens.push(w);
            }
            continue;
        }
        if c == b'\\' && quote != Single {
            if src[i..].starts_with(b"\r\n") {
                i += 2;
                continue;
            }
            let Some(&next) = src.get(i) else {
                return Err(error(i - 1, "trailing escape"));
            };
            i += 1;
            if next == b'\n' {
                continue;
            }
            let out = word.get_or_insert_default();
            if quote == Ansi {
                ansi_escape(next, src, &mut i, out)?;
            } else {
                if quote == Double && !b"\\\"$\x60".contains(&next) {
                    out.push(b'\\');
                }
                out.push(next);
            }
            continue;
        }
        let out = word.get_or_insert_default();
        match (quote, c) {
            (Single | Ansi, b'\'') | (Double, b'"') => quote = Bare,
            (Bare, b'\'' | b'"') => {
                opened = i - 1;
                quote = if c == b'\'' { Single } else { Double };
            }
            (Bare, b'$') if src.get(i) == Some(&b'\'') => {
                opened = i - 1;
                quote = Ansi;
                i += 1;
            }
            _ => out.push(c),
        }
    }
    if quote != Bare {
        return Err(error(opened, "unterminated quote"));
    }
    if let Some(w) = word {
        tokens.push(w);
    }
    Ok(tokens)
}

fn ansi_escape(c: u8, src: &[u8], i: &mut usize, out: &mut Vec<u8>) -> Result<(), CurlError> {
    out.push(match c {
        b'n' => b'\n',
        b'r' => b'\r',
        b't' => b'\t',
        b'a' => 7,
        b'b' => 8,
        b'e' | b'E' => 27,
        b'f' => 12,
        b'v' => 11,
        b'\\' | b'\'' | b'"' | b'?' => c,
        b'x' | b'u' | b'U' | b'0'..=b'7' => {
            let (radix, width) = match c {
                b'x' => (16, 2),
                b'u' => (16, 4),
                b'U' => (16, 8),
                _ => {
                    *i -= 1;
                    (8, 3)
                }
            };
            let start = *i;
            let mut value = 0;
            while *i - start < width && *i < src.len() {
                let Some(digit) = (src[*i] as char).to_digit(radix) else {
                    break;
                };
                value = value * radix + digit;
                *i += 1;
            }
            if *i == start {
                return Err(error(start, "missing escape digits"));
            }
            if matches!(c, b'u' | b'U') {
                let ch = char::from_u32(value).ok_or_else(|| error(start, "invalid code point"))?;
                out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
                return Ok(());
            }
            value as u8
        }
        _ => {
            out.extend_from_slice(&[b'\\', c]);
            return Ok(());
        }
    });
    Ok(())
}

pub(super) fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

pub(super) fn body(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes)
        && !bytes.iter().any(u8::is_ascii_control)
    {
        return quote(s);
    }
    format!("$'{}'", hex_body(bytes))
}

pub(super) fn hex_body(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(bytes.len() * 4);
    for b in bytes {
        write!(result, "\\x{b:02x}").unwrap();
    }
    result
}

pub(super) fn inline_stdin(tokens: &[Vec<u8>]) -> Result<Option<Vec<u8>>, CurlError> {
    let [cmd, fmt, hex, pipe, curl, ..] = tokens else {
        return Ok(None);
    };
    if cmd != b"printf" || fmt != b"%b" || pipe != b"|" || curl != b"curl" {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(hex.len() / 4);
    for chunk in hex.chunks(4) {
        let [b'\\', b'x', hi, lo] = *chunk else {
            return Err(error(0, "expected hexadecimal stdin"));
        };
        let digit = |b: u8| {
            (b as char)
                .to_digit(16)
                .ok_or_else(|| error(0, "invalid hexadecimal stdin"))
        };
        bytes.push((digit(hi)? * 16 + digit(lo)?) as u8);
    }
    Ok(Some(bytes))
}
