//! Named environments and single-pass byte templates. The active project
//! environment overlays the active global one. Secrets are redacted in Debug,
//! but serialized in full. Persist them only in protected storage.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Variable {
    pub name: String,
    pub value: String,
    pub secret: bool,
}

impl fmt::Debug for Variable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Variable")
            .field("name", &self.name)
            .field("value", &if self.secret { "[secret]" } else { &self.value })
            .field("secret", &self.secret)
            .finish()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Environment {
    pub name: String,
    pub variables: Vec<Variable>,
}

impl Environment {
    pub fn set(&mut self, variable: Variable) {
        if let Some(old) = self.variables.iter_mut().find(|v| v.name == variable.name) {
            *old = variable;
        } else {
            self.variables.push(variable);
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    pub environments: BTreeMap<String, Environment>,
    pub active: Option<String>,
}

impl Scope {
    /// Insert or replace a named environment and select it.
    pub fn select(&mut self, env: Environment) {
        self.active = Some(env.name.clone());
        self.environments.insert(env.name.clone(), env);
    }

    pub fn active(&self) -> Option<&Environment> {
        self.environments.get(self.active.as_ref()?)
    }

    fn lookup(&self, name: &str) -> Option<&Variable> {
        self.active()?.variables.iter().find(|v| v.name == name)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Environments {
    pub global: Scope,
    pub projects: BTreeMap<String, Scope>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnknownVariable {
    pub name: String,
    /// Byte range of the entire placeholder in the input.
    pub range: Range<usize>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Substitution {
    pub bytes: Vec<u8>,
    pub unknown: Vec<UnknownVariable>,
    /// Ranges to mask in a preview of the output.
    pub secrets: Vec<Range<usize>>,
}

impl Environments {
    pub fn lookup(&self, project: Option<&str>, name: &str) -> Option<&Variable> {
        project
            .and_then(|id| self.projects.get(id))
            .and_then(|scope| scope.lookup(name))
            .or_else(|| self.global.lookup(name))
    }

    /// Expand double-braced names without recursing into values. A backslash
    /// escapes an opening delimiter, two backslashes before it yield one
    /// literal slash and a substitution. Missing names stay intact.
    pub fn substitute(&self, project: Option<&str>, input: &[u8]) -> Substitution {
        let mut result = Substitution {
            bytes: Vec::with_capacity(input.len()),
            unknown: vec![],
            secrets: vec![],
        };
        let mut i = 0;
        while i < input.len() {
            let start = i;
            while input.get(i) == Some(&b'\\') {
                i += 1;
            }
            if !input[i..].starts_with(b"{{") {
                i = (i + 1).min(input.len());
                result.bytes.extend_from_slice(&input[start..i]);
                continue;
            }
            result
                .bytes
                .extend_from_slice(&input[start..start + (i - start) / 2]);
            if (i - start) % 2 == 1 {
                result.bytes.extend_from_slice(b"{{");
                i += 2;
                continue;
            }
            let Some(len) = input[i + 2..].windows(2).position(|w| w == b"}}") else {
                result.bytes.extend_from_slice(&input[i..]);
                break;
            };
            let end = i + len + 4;
            let name = std::str::from_utf8(&input[i + 2..end - 2])
                .map(str::trim)
                .ok();
            if let Some(value) = name.and_then(dynamic) {
                result.bytes.extend_from_slice(value.as_bytes());
            } else if let Some(variable) = name.and_then(|n| self.lookup(project, n)) {
                let offset = result.bytes.len();
                result.bytes.extend_from_slice(variable.value.as_bytes());
                if variable.secret {
                    result.secrets.push(offset..result.bytes.len());
                }
            } else {
                result.bytes.extend_from_slice(&input[i..end]);
                result.unknown.push(UnknownVariable {
                    name: String::from_utf8_lossy(&input[i + 2..end - 2])
                        .trim()
                        .to_owned(),
                    range: i..end,
                });
            }
            i = end;
        }
        result
    }
}

fn dynamic(name: &str) -> Option<String> {
    Some(match name {
        "$uuid" => {
            let n = rand::random::<u128>();
            let n = (n & !(0xf << 76 | 3 << 62)) | (4 << 76) | (2 << 62);
            let hex = format!("{n:032x}");
            format!(
                "{}-{}-{}-{}-{}",
                &hex[..8],
                &hex[8..12],
                &hex[12..16],
                &hex[16..20],
                &hex[20..]
            )
        }
        "$timestamp" => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .to_string(),
        "$randomInt" => rand::random::<u32>().to_string(),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(name: &str, value: &str) -> Environment {
        Environment {
            name: name.into(),
            variables: vec![Variable {
                name: "id".into(),
                value: value.into(),
                secret: true,
            }],
        }
    }

    #[test]
    fn scope_fallback_and_switch() {
        let mut env = Environments::default();
        env.global.select(environment("dev", "global"));
        let mut local = environment("a", "local");
        local.set(Variable {
            name: "id".into(),
            value: "{{id}}".into(),
            secret: true,
        });
        assert!(!format!("{local:?}").contains("{{id}}"));
        env.projects.entry("p".into()).or_default().select(local);
        let mut env: Environments =
            serde_json::from_slice(&serde_json::to_vec(&env).unwrap()).unwrap();
        let out = env.substitute(Some("p"), b"\xff{{ id }}!");
        assert_eq!(out.bytes, b"\xff{{id}}!");
        assert_eq!(out.secrets.len(), 1);
        assert_eq!(out.secrets[0], 1..7);
        assert_eq!(env.substitute(Some("q"), b"{{id}}").bytes, b"global");
        env.projects.get_mut("p").unwrap().active = None;
        assert_eq!(env.substitute(Some("p"), b"{{id}}").bytes, b"global");
    }

    #[test]
    fn escapes_binary_and_offsets() {
        let mut env = Environments::default();
        env.global.select(environment("dev", "ok"));
        let input = b"\xff\\{{id}}\\\\{{id}} {{x}}{{x}} {{end\\";
        let out = env.substitute(None, input);
        assert_eq!(out.bytes, b"\xff{{id}}\\ok {{x}}{{x}} {{end\\");
        assert_eq!(out.unknown.len(), 2);
        for unknown in out.unknown {
            assert_eq!(&input[unknown.range], b"{{x}}");
        }
    }

    #[test]
    fn helpers_are_typed_and_generated_per_occurrence() {
        let out = Environments::default()
            .substitute(None, b"{{$uuid}} {{$uuid}} {{$timestamp}} {{$randomInt}}");
        assert!(out.unknown.is_empty());
        let s = String::from_utf8(out.bytes).unwrap();
        let parts: Vec<_> = s.split(' ').collect();
        assert_ne!(parts[0], parts[1]);
        assert!(
            regex::Regex::new(
                r"^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$"
            )
            .unwrap()
            .is_match(parts[0])
        );
        assert!(parts[2].parse::<u64>().unwrap() > 0);
        parts[3].parse::<u32>().unwrap();
    }
}
