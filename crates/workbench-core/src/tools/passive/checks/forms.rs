//! Small HTML policy lexer. Skip comments and raw-text elements. It does
//! not execute scripts, resolve entities or emulate browser error recovery.
use super::{Evidence, Exchange, Incomplete, body, html, mark};
use regex::bytes::Regex;
use std::sync::LazyLock;

pub(super) fn password_transport(x: &Exchange<'_>) -> Result<Option<Evidence>, Incomplete> {
    inspect(x, Policy::Transport)
}

pub(super) fn password_autocomplete(x: &Exchange<'_>) -> Result<Option<Evidence>, Incomplete> {
    inspect(x, Policy::Purpose)
}

pub(super) fn mixed(x: &Exchange<'_>) -> Result<Option<Evidence>, Incomplete> {
    inspect(x, Policy::Mixed)
}

#[derive(Clone, Copy, PartialEq)]
enum Policy {
    Transport,
    Purpose,
    Mixed,
}

fn inspect(x: &Exchange<'_>, policy: Policy) -> Result<Option<Evidence>, Incomplete> {
    if !html(x) || (policy == Policy::Mixed && x.url.scheme() != "https") {
        return Ok(None);
    }
    static TAG: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?-u)<!--|<(/?[a-zA-Z][a-zA-Z0-9:-]*)(?:[^<>"']|"[^"]*"|'[^']*')*>"#).unwrap()
    });
    static ATTR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?-u)\s+([^\s=/>]+)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#).unwrap()
    });
    let bytes = body(x)?;
    let mut offset = 0;
    let mut insecure_action = false;
    for _ in 0..4096 {
        let Some(cap) = TAG.captures_at(bytes, offset) else {
            return Ok(None);
        };
        let tag = cap.get(0).unwrap();
        offset = tag.end();
        if tag.as_bytes() == b"<!--" {
            let Some(end) = bytes[offset..].windows(3).position(|w| w == b"-->") else {
                return Ok(None);
            };
            offset += end + 3;
            continue;
        }
        let name = cap.get(1).unwrap().as_bytes().to_ascii_lowercase();
        if tag.len() > 16384 {
            return Err(Incomplete::Budget);
        }
        let mut password = false;
        let mut purpose = false;
        let mut cleartext = false;
        for a in ATTR.captures_iter(tag.as_bytes()) {
            let key = a[1].to_ascii_lowercase();
            let value = (2..=4)
                .find_map(|i| a.get(i))
                .unwrap()
                .as_bytes()
                .trim_ascii()
                .to_ascii_lowercase();
            match (name.as_slice(), key.as_slice()) {
                (b"input", b"type") => password = value == b"password",
                (b"input", b"autocomplete") => {
                    purpose = value
                        .split(u8::is_ascii_whitespace)
                        .any(|s| matches!(s, b"current-password" | b"new-password"))
                }
                (b"form", b"action")
                | (b"link", b"href")
                | (b"img" | b"script" | b"iframe" | b"audio" | b"video" | b"source", b"src") => {
                    cleartext |= value.starts_with(b"http://")
                }
                _ => (),
            }
        }
        match name.as_slice() {
            b"form" => insecure_action = cleartext,
            b"/form" => insecure_action = false,
            b"input" if password => match policy {
                Policy::Transport if insecure_action || x.url.scheme() == "http" => {
                    return Ok(mark(
                        x,
                        tag.range(),
                        "A password input is on HTTP or inside a form with an HTTP action.",
                    ));
                }
                Policy::Purpose if !purpose => {
                    return Ok(mark(
                        x,
                        tag.range(),
                        "A password input lacks a current-password or new-password autocomplete token.",
                    ));
                }
                _ => (),
            },
            _ if policy == Policy::Mixed && cleartext => {
                return Ok(mark(
                    x,
                    tag.range(),
                    "A subresource uses an explicit HTTP URL.",
                ));
            }
            _ => (),
        }
        if matches!(
            name.as_slice(),
            b"script" | b"style" | b"textarea" | b"title"
        ) {
            let close = [b"</".as_slice(), &name, b">"].concat();
            let Some(end) = bytes[offset..]
                .windows(close.len())
                .position(|w| w.eq_ignore_ascii_case(&close))
            else {
                return Ok(None);
            };
            offset += end + close.len();
        }
    }
    Err(Incomplete::Budget)
}
