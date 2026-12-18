//! Bounded side-by-side comparison. All byte ranges index the original inputs,
//! including line terminators. Unit ranges count lines, word tokens (including
//! punctuation and whitespace), or bytes according to the returned mode.
//! Myers falls back to coarser edits after the shared time budget expires.

use serde::{Deserialize, Serialize};
use similar::{Algorithm, DiffOp, DiffTag, capture_diff_slices_deadline, group_diff_ops};
use std::{
    ops::Range,
    time::{Duration, Instant},
};

pub const MAX_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    Line,
    Word,
    Byte,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub mode: Mode,
    pub context: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: Mode::Line,
            context: 3,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Equal,
    Insert,
    Delete,
    Replace,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ranges {
    pub left: Range<usize>,
    pub right: Range<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edit {
    pub kind: Kind,
    pub units: Ranges,
    pub bytes: Ranges,
    /// Changed Unicode scalar runs in paired lines, in absolute byte offsets.
    pub highlights: Vec<Ranges>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hunk {
    pub units: Ranges,
    pub bytes: Ranges,
    pub edits: Vec<Edit>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Summary {
    /// Replacements count towards both removed and added.
    pub removed: usize,
    pub added: usize,
    pub unchanged: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comparison {
    pub mode: Mode,
    pub binary: bool,
    pub summary: Summary,
    pub hunks: Vec<Hunk>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("each comparison input is limited to {MAX_BYTES} bytes")]
pub struct TooLarge;

pub fn hex(bytes: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(bytes)
}

fn text(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes)
        .ok()
        .filter(|s| !s.chars().any(|c| c.is_control() && !c.is_whitespace()))
}

struct Tokens<'a> {
    values: Vec<&'a str>,
    offsets: Vec<usize>,
}

impl<'a> Tokens<'a> {
    fn split(s: &'a str, mode: Mode) -> Self {
        let mut offsets = Vec::new();
        if mode == Mode::Line {
            let mut start = 0;
            for line in s.split_inclusive('\n') {
                offsets.push(start);
                start += line.len()
            }
        } else {
            let mut prev = None;
            for (i, c) in s.char_indices() {
                let class = if c.is_alphanumeric() || c == '_' {
                    1
                } else if c.is_whitespace() {
                    2
                } else {
                    0
                };
                if mode == Mode::Byte || class == 0 || prev != Some(class) {
                    offsets.push(i)
                }
                prev = Some(class)
            }
        }
        offsets.push(s.len());
        let values = offsets.windows(2).map(|p| &s[p[0]..p[1]]).collect();
        Self { values, offsets }
    }

    fn bytes(&self, range: Range<usize>, base: usize) -> Range<usize> {
        base + self.offsets[range.start]..base + self.offsets[range.end]
    }
}

fn changes(a: &Tokens<'_>, b: &Tokens<'_>, deadline: Instant) -> Vec<DiffOp> {
    capture_diff_slices_deadline(Algorithm::Myers, &a.values, &b.values, Some(deadline))
}

fn highlights(a: &Tokens<'_>, b: &Tokens<'_>, units: &Ranges, deadline: Instant) -> Vec<Ranges> {
    let mut result = Vec::new();
    for (i, j) in units.left.clone().zip(units.right.clone()) {
        if Instant::now() >= deadline {
            break;
        }
        // In text mode these split at scalar boundaries, never inside UTF-8.
        let x = Tokens::split(a.values[i], Mode::Byte);
        let y = Tokens::split(b.values[j], Mode::Byte);
        for op in changes(&x, &y, deadline) {
            if op.tag() != DiffTag::Equal {
                result.push(Ranges {
                    left: x.bytes(op.old_range(), a.offsets[i]),
                    right: y.bytes(op.new_range(), b.offsets[j]),
                });
            }
        }
    }
    result
}

/// Compare with the requested context on either side of each change.
/// Invalid UTF-8 or binary controls on either side select byte mode.
pub fn compare(left: &[u8], right: &[u8], config: Config) -> Result<Comparison, TooLarge> {
    if left.len().max(right.len()) > MAX_BYTES {
        return Err(TooLarge);
    }
    let strings = text(left).zip(text(right));
    let binary = strings.is_none();
    let mode = if binary { Mode::Byte } else { config.mode };
    let deadline = Instant::now() + Duration::from_secs(1);
    let tokens = strings
        .filter(|_| mode != Mode::Byte)
        .map(|(l, r)| (Tokens::split(l, mode), Tokens::split(r, mode)));
    let ops = match &tokens {
        Some((a, b)) => changes(a, b, deadline),
        None => capture_diff_slices_deadline(Algorithm::Myers, left, right, Some(deadline)),
    };
    let mut summary = Summary::default();
    for op in &ops {
        if op.tag() == DiffTag::Equal {
            summary.unchanged += op.old_range().len()
        } else {
            summary.removed += op.old_range().len();
            summary.added += op.new_range().len()
        }
    }
    let bytes = |u: &Ranges| match &tokens {
        Some((a, b)) => Ranges {
            left: a.bytes(u.left.clone(), 0),
            right: b.bytes(u.right.clone(), 0),
        },
        None => u.clone(),
    };
    let mut hunks = Vec::new();
    for group in group_diff_ops(ops, config.context.min(MAX_BYTES)) {
        let (Some(first), Some(last)) = (group.first(), group.last()) else {
            continue;
        };
        let units = Ranges {
            left: first.old_range().start..last.old_range().end,
            right: first.new_range().start..last.new_range().end,
        };
        let mut edits = Vec::new();
        for op in group {
            if op.old_range().is_empty() && op.new_range().is_empty() {
                continue;
            }
            let kind = match op.tag() {
                DiffTag::Equal => Kind::Equal,
                DiffTag::Replace => Kind::Replace,
                DiffTag::Insert => Kind::Insert,
                DiffTag::Delete => Kind::Delete,
            };
            let units = Ranges {
                left: op.old_range(),
                right: op.new_range(),
            };
            let highlights = match &tokens {
                Some((a, b)) if mode == Mode::Line && kind == Kind::Replace => {
                    highlights(a, b, &units, deadline)
                }
                _ => Vec::new(),
            };
            edits.push(Edit {
                kind,
                bytes: bytes(&units),
                units,
                highlights,
            });
        }
        hunks.push(Hunk {
            bytes: bytes(&units),
            units,
            edits,
        })
    }
    Ok(Comparison {
        mode,
        binary,
        summary,
        hunks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unicode_line_ranges() {
        let a = "head\n💡cat\nend";
        let b = "head\n💡cut\nend";
        let c = compare(
            a.as_bytes(),
            b.as_bytes(),
            Config {
                mode: Mode::Line,
                context: 0,
            },
        )
        .unwrap();
        assert_eq!(
            c.summary,
            Summary {
                removed: 1,
                added: 1,
                unchanged: 2
            }
        );
        let e = &c.hunks[0].edits[0];
        assert_eq!(&a[e.bytes.left.clone()], "💡cat\n");
        assert_eq!(&a[e.highlights[0].left.clone()], "a");
        assert_eq!(&b[e.highlights[0].right.clone()], "u");
    }

    #[test]
    fn word_tokens() {
        let c = compare(
            b"one, two",
            b"one, three",
            Config {
                mode: Mode::Word,
                context: 0,
            },
        )
        .unwrap();
        assert_eq!(c.summary.unchanged, 3);
        assert_eq!(c.hunks[0].bytes.right, 5..10);
    }

    #[test]
    fn binary_fallback() {
        let c = compare(&[0, 255], &[0, 128], Config::default()).unwrap();
        assert_eq!(c.mode, Mode::Byte);
        assert!(c.binary);
        assert_eq!(hex(&[0, 128]), "0080");
        assert_eq!(c.hunks[0].edits[1].bytes.left, 1..2);
    }

    #[test]
    fn context_groups() {
        let c = compare(
            b"a\nb\nc\nd\ne\n",
            b"A\nb\nc\nd\nE\n",
            Config {
                mode: Mode::Line,
                context: 1,
            },
        )
        .unwrap();
        assert_eq!(c.hunks.len(), 2);
        assert_eq!(c.hunks[1].units.left, 3..5);
    }

    #[test]
    fn empty_and_limits() {
        assert_eq!(
            compare(&vec![0; MAX_BYTES + 1], b"", Config::default()),
            Err(TooLarge)
        );
        for mode in [Mode::Line, Mode::Word, Mode::Byte] {
            let config = Config {
                mode,
                context: usize::MAX,
            };
            assert!(compare(b"same", b"same", config).unwrap().hunks.is_empty());
            assert_eq!(compare(b"", b"a", config).unwrap().summary.added, 1);
            assert_eq!(compare(b"b", b"", config).unwrap().summary.removed, 1);
        }
    }
}
