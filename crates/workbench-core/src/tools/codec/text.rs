use super::{
    Entity, Error,
    Format::{self, *},
    MAX_BYTES, UrlMode, invalid, utf8,
};
use markup5ever::data::NAMED_ENTITIES;
use std::{collections::HashMap, io::Write, sync::LazyLock};

static NAMES: LazyLock<HashMap<u32, &'static str>> = LazyLock::new(|| {
    let mut names = HashMap::new();
    for (&name, &(cp, next)) in NAMED_ENTITIES.entries() {
        if next == 0 && name.ends_with(';') {
            let best = names.entry(cp).or_insert(name);
            let rank = |s: &'static str| (s.len(), s.bytes().any(|b| b.is_ascii_uppercase()), s);
            if rank(name) < rank(best) {
                *best = name
            }
        }
    }
    names
});

fn html(input: &str, style: Entity, encode: bool) -> Result<Vec<u8>, Error> {
    let mut out = String::new();
    if encode {
        use std::fmt::Write;
        for c in input.chars() {
            let cp = c as u32;
            match style {
                Entity::Decimal => write!(out, "&#{cp};"),
                Entity::Hex => write!(out, "&#x{cp:X};"),
                Entity::Named if c.is_ascii() && !"&<>\"'".contains(c) => {
                    out.push(c);
                    Ok(())
                }
                Entity::Named => {
                    if let Some(name) = NAMES.get(&cp) {
                        write!(out, "&{name}")
                    } else {
                        write!(out, "&#{cp};")
                    }
                }
            }
            .map_err(|_| Error::Limit)?;
            if out.len() > MAX_BYTES {
                return Err(Error::Limit);
            }
        }
    } else {
        let mut rest = input;
        while let Some((before, after)) = rest.split_once('&') {
            out.push_str(before);
            let offset = input.len() - after.len() - 1;
            let bad = || invalid("HTML entity", offset);
            let Some(end) = after.bytes().take(40).position(|b| b == b';') else {
                if after.starts_with('#') {
                    return Err(bad());
                }
                out.push('&');
                rest = after;
                continue;
            };
            let name = &after[..=end];
            if let Some(num) = after[..end].strip_prefix('#') {
                let (digits, radix) = num.strip_prefix(['x', 'X']).map_or((num, 10), |s| (s, 16));
                out.push(
                    u32::from_str_radix(digits, radix)
                        .ok()
                        .and_then(char::from_u32)
                        .ok_or_else(bad)?,
                );
            } else if let Some(&(a, b)) = NAMED_ENTITIES.get(name) {
                out.push(char::from_u32(a).ok_or_else(bad)?);
                if b != 0 {
                    out.push(char::from_u32(b).ok_or_else(bad)?)
                }
            } else {
                out.push('&');
                rest = after;
                continue;
            }
            rest = &after[end + 1..];
        }
        out.push_str(rest);
    }
    Ok(out.into_bytes())
}

fn number(input: &[u8], start: usize, width: usize, base: u32) -> Result<u16, Error> {
    let mut value = 0;
    for i in start..start + width {
        let d = input
            .get(i)
            .and_then(|&b| (b as char).to_digit(base))
            .ok_or_else(|| invalid("digit", i))?;
        value = value * base as u16 + d as u16;
    }
    Ok(value)
}

fn unicode(input: &[u8], encode: bool) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    if encode {
        for u in utf8(input)?.encode_utf16() {
            write!(out, "\\u{u:04X}").map_err(|_| Error::Limit)?;
            if out.len() > MAX_BYTES {
                return Err(Error::Limit);
            }
        }
    } else {
        utf8(input)?;
        let mut i = 0;
        while i < input.len() {
            if !input[i..].starts_with(b"\\u") {
                out.push(input[i]);
                i += 1;
                continue;
            }
            let first = number(input, i + 2, 4, 16)?;
            let mut units = [first, 0];
            let pair = (0xd800..=0xdbff).contains(&first);
            if pair && input[i + 6..].starts_with(b"\\u") {
                units[1] = number(input, i + 8, 4, 16)?
            }
            let c = char::decode_utf16(units)
                .next()
                .and_then(Result::ok)
                .ok_or_else(|| invalid("surrogate", i))?;
            out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            i += if pair { 12 } else { 6 };
        }
    }
    Ok(out)
}

pub(super) fn transform(f: Format, input: &[u8], encode: bool) -> Result<Vec<u8>, Error> {
    match f {
        Html(style) => return html(utf8(input)?, style, encode),
        UnicodeEscape => return unicode(input, encode),
        Hex { separator: Some(s) } if !s.is_ascii() || s.is_ascii_hexdigit() => {
            return Err(invalid("separator", 0));
        }
        _ => (),
    }
    let mut out = Vec::new();
    let mut i = 0;
    let mut column = 0;
    while i < input.len() {
        if out.len() > MAX_BYTES {
            return Err(Error::Limit);
        }
        let b = input[i];
        if encode {
            match f {
                Url(mode) => {
                    let plain = b.is_ascii_alphanumeric() || b"-._~".contains(&b);
                    let reserved = b":/?#[]@!$&'()*+,;=".contains(&b);
                    if (mode != UrlMode::All && plain) || (mode == UrlMode::Full && reserved) {
                        out.push(b);
                        Ok(())
                    } else {
                        write!(out, "%{b:02X}")
                    }
                }
                ByteEscape => write!(out, "\\x{b:02x}"),
                Hex { separator } => {
                    if i != 0
                        && let Some(s) = separator
                    {
                        out.push(s)
                    }
                    write!(out, "{b:02x}")
                }
                Binary | Octal => {
                    if i != 0 {
                        out.push(b' ')
                    }
                    if f == Binary {
                        write!(out, "{b:08b}")
                    } else {
                        write!(out, "{b:03o}")
                    }
                }
                QuotedPrintable => {
                    if input[i..].starts_with(b"\r\n") {
                        out.extend_from_slice(b"\r\n");
                        i += 2;
                        column = 0;
                        continue;
                    }
                    let safe = (33..=126).contains(&b) && b != b'=';
                    let width = if safe { 1 } else { 3 };
                    if column + width > 75 {
                        out.extend_from_slice(b"=\r\n");
                        column = 0
                    }
                    column += width;
                    if safe {
                        out.push(b);
                        Ok(())
                    } else {
                        write!(out, "={b:02X}")
                    }
                }
                _ => return Err(invalid("format", 0)),
            }
            .map_err(|_| Error::Limit)?;
            i += 1;
        } else {
            let (skip, width, base) = match f {
                Url(_) if b == b'%' => (1, 2, 16),
                ByteEscape if input[i..].starts_with(b"\\x") => (2, 2, 16),
                QuotedPrintable if b == b'=' => {
                    if input[i..].starts_with(b"=\r\n") {
                        i += 3;
                        continue;
                    }
                    if input[i..].starts_with(b"=\n") {
                        i += 2;
                        continue;
                    }
                    (1, 2, 16)
                }
                Hex { separator } => {
                    if separator.map_or_else(|| b" \t\r\n:-,".contains(&b), |s| s == b) {
                        i += 1;
                        continue;
                    }
                    (0, 2, 16)
                }
                Binary | Octal if b.is_ascii_whitespace() => {
                    i += 1;
                    continue;
                }
                Binary => (0, 8, 2),
                Octal => (0, 3, 8),
                _ => {
                    out.push(b);
                    i += 1;
                    continue;
                }
            };
            let n = number(input, i + skip, width, base)?;
            out.push(u8::try_from(n).map_err(|_| invalid("byte", i))?);
            i += skip + width;
        }
    }
    Ok(out)
}
