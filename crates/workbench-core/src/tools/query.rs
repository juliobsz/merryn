//! Traffic filters, custom columns and streaming project search.
//!
//! ```text
//! expression = term ("or" term)*
//! term       = factor ("and" factor)*
//! factor     = "not" factor | "(" expression ")" | "preset:" string
//!            | field operator value | value
//! field      = "req." (method|host|port|path|query|ext|headers|body|len|raw)
//!            | "resp." (status|len|body|mime|time|raw)
//!            | ("req.header"|"resp.header") "[" string "]"
//!            | row.id | source | scope | color | note | state
//! operator   = eq | ne | gt | gte | lt | lte | cont | ncont | like | nlike
//!            | regex | nregex | "=" | "!=" | ">" | ">=" | "<" | "<=" | "~" | contains
//! value      = integer | string | bare-word
//! ```
//!
//! Keywords ignore ASCII case. Quote reserved words and punctuation with
//! single or double quotes. Escapes include backslash, quotes, \n, \r and \t.
//! A standalone value searches both reconstructed messages, authority and
//! annotations, ignoring ASCII case. Comparisons are case sensitive except
//! for literal host comparisons (ASCII folding) and LIKE (% for any run,
//! _ for one character, case insensitive).
//! ~ means regex. Header names ignore ASCII case and repeated fields match
//! existentially. Negative operators complement the positive match, including
//! on absent fields. Scope values are in, out and unlabelled.
//!
//! Paths exclude the query, extensions omit the dot, ports are explicit.
//! Lengths count committed body bytes and times are milliseconds. Raw means
//! reconstructed start line and ordered headers with CRLF, then the body.
//! Filter predicates and columns see a bounded prefix per body. [GlobalSearch]
//! scans the entire committed body in overlapping windows. Text is matched
//! after undoing Content-Encoding (gzip, deflate, br, zstd).
//!
//! Use [parse] to edit a filter, [Query::with_presets] to compile references,
//! and [Query::page] on a worker thread. Use [normalize] for new saved filters
//! and [translate_history] to import v1. The v1 writer only accepts v1 text.

mod columns;
mod eval;
mod live;
mod plan;
mod search;
mod syntax;

pub use columns::*;
pub(crate) use eval::encoding_headers;
pub use eval::*;
pub use live::LiveView;
pub use plan::*;
pub use search::*;
pub use syntax::*;

#[cfg(test)]
mod tests;
