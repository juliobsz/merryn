use super::{FieldKind, HeaderList, View};

impl View<'_> {
    pub(super) fn body(&mut self, headers: &HeaderList, start: usize) {
        if headers.get("transfer-encoding").is_some()
            || headers
                .get_all("content-encoding")
                .any(|v| !v.eq_ignore_ascii_case("identity"))
        {
            return;
        }
        let ct = headers.get("content-type").unwrap_or("");
        let media = ct.split(';').next().unwrap().trim().to_ascii_lowercase();
        let body = &self.raw[start..];
        if media == "application/json"
            || media.ends_with("+json")
            || media.is_empty() && matches!(body.trim_ascii_start().first(), Some(b'{' | b'['))
        {
            // Validate syntax and recursion depth first, then walk the source
            // to retain duplicate keys, numeric spelling and whitespace.
            if serde_json::from_slice::<serde_json::Value>(body).is_ok() {
                let before = self.fields.len();
                let mut pos = start;
                if self.json(&mut pos, "").is_none() {
                    self.fields.truncate(before);
                }
            }
        } else if !self.response && media == "application/x-www-form-urlencoded" {
            self.pairs(FieldKind::Form, start..self.raw.len(), None);
        } else if !self.response
            && media == "multipart/form-data"
            && let Some(boundary) = parameter(ct, "boundary")
            && (1..=70).contains(&boundary.len())
        {
            self.multipart(start, &boundary);
        }
    }

    fn json(&mut self, pos: &mut usize, path: &str) -> Option<()> {
        let raw = self.raw;
        skip(raw, pos);
        let start = *pos;
        match *raw.get(start)? {
            open @ (b'{' | b'[') => {
                let close = if open == b'{' { b'}' } else { b']' };
                *pos += 1;
                skip(raw, pos);
                let mut preceding_comma = None;
                let mut index = 0;
                while *raw.get(*pos)? != close {
                    let member = *pos;
                    let key = if open == b'{' {
                        let key_start = *pos;
                        string(raw, pos)?;
                        let name = serde_json::from_slice::<String>(&raw[key_start..*pos]).ok()?;
                        skip(raw, pos);
                        *pos += 1; // colon
                        skip(raw, pos);
                        name.replace('~', "~0").replace('/', "~1")
                    } else {
                        index.to_string()
                    };
                    let leaf = !matches!(raw.get(*pos), Some(b'{' | b'['));
                    let member_path = format!("{path}/{key}");
                    let value_start = *pos;
                    self.json(pos, &member_path)?;
                    if !leaf && self.for_removal {
                        self.push(FieldKind::Json, member_path, value_start..*pos, None);
                    }
                    let end = *pos;
                    skip(raw, pos);
                    let more = *raw.get(*pos)? == b',';
                    if leaf || self.for_removal {
                        let span = if more {
                            member..*pos + 1
                        } else {
                            preceding_comma.unwrap_or(member)..end
                        };
                        self.fields.last_mut()?.removal = Some(span);
                    }
                    if !more {
                        break;
                    }
                    preceding_comma = Some(*pos);
                    *pos += 1;
                    skip(raw, pos);
                    index += 1;
                }
                *pos += 1;
            }
            c => {
                if c == b'"' {
                    string(raw, pos)?;
                } else {
                    while raw
                        .get(*pos)
                        .is_some_and(|b| !b.is_ascii_whitespace() && !b",]}".contains(b))
                    {
                        *pos += 1;
                    }
                }
                self.push(FieldKind::Json, path, start..*pos, None);
            }
        }
        Some(())
    }

    fn multipart(&mut self, start: usize, boundary: &str) {
        let marker = format!("--{boundary}");
        let mut previous = None;
        let mut offset = start;
        let before = self.fields.len();
        for line in self.raw[start..].split_inclusive(|&b| b == b'\n') {
            let end = offset + line.len();
            let trimmed = line.trim_ascii_end();
            if let Some(tail) = trimmed.strip_prefix(marker.as_bytes())
                && (tail.is_empty() || tail == b"--")
            {
                if let Some((begin, content)) = previous {
                    let part = &self.raw[content..offset];
                    let stripped = part
                        .strip_suffix(b"\r\n")
                        .or_else(|| part.strip_suffix(b"\n"))
                        .unwrap_or(part);
                    let mut value_start = content;
                    let mut name = None;
                    for header in stripped.split_inclusive(|&b| b == b'\n') {
                        value_start += header.len();
                        if header == b"\r\n" || header == b"\n" {
                            if let Some(name) = name {
                                self.push(
                                    FieldKind::Multipart,
                                    name,
                                    value_start..content + stripped.len(),
                                    Some(begin..offset),
                                );
                            }
                            break;
                        }
                        if let Ok(line) = std::str::from_utf8(header)
                            && let Some((key, value)) = line.split_once(':')
                            && key.eq_ignore_ascii_case("content-disposition")
                        {
                            name = parameter(value, "name");
                        }
                    }
                }
                if tail == b"--" {
                    return;
                }
                previous = Some((offset, end));
            }
            offset = end;
        }
        self.fields.truncate(before);
    }
}

fn skip(raw: &[u8], pos: &mut usize) {
    while raw.get(*pos).is_some_and(u8::is_ascii_whitespace) {
        *pos += 1;
    }
}

fn string(raw: &[u8], pos: &mut usize) -> Option<()> {
    *pos += 1;
    while let Some(&b) = raw.get(*pos) {
        *pos += 1;
        if b == b'"' {
            return Some(());
        }
        if b == b'\\' {
            *pos += 1;
        }
    }
    None
}

// Semicolons inside quoted parameter values are data, not separators.
fn parameter(line: &str, key: &str) -> Option<String> {
    let mut quoted = false;
    let mut escaped = false;
    for part in line
        .split(|c| {
            if escaped {
                escaped = false;
            } else if quoted && c == '\\' {
                escaped = true;
            } else if c == '"' {
                quoted = !quoted;
            } else if c == ';' && !quoted {
                return true;
            }
            false
        })
        .skip(1)
    {
        if let Some((name, v)) = part.split_once('=')
            && name.trim().eq_ignore_ascii_case(key)
        {
            let v = v.trim();
            return Some(
                v.strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .unwrap_or(v)
                    .replace("\\\"", "\"")
                    .replace("\\\\", "\\"),
            );
        }
    }
    None
}
