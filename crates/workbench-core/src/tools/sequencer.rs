//! Token sampling and descriptive statistics. Character positions describe the
//! original text. Bit positions, chi-square, correlation, and the historical
//! FIPS 140-2 tests use the chosen representation, most significant bit first.
//! Statistical tests cannot certify unpredictability or generator security.

use data_encoding as data;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
mod collector;
pub use collector::{
    Config, Control, Extraction, MAX_CONCURRENCY, MAX_DELAY_MS, Progress, Sample, collect,
    collect_with_task,
};
mod fips;
pub use fips::Fips;
#[cfg(test)]
mod tests;

pub const MAX_TOKENS: usize = 100_000;
pub const MAX_TOKEN_BYTES: usize = 4096;
pub const MAX_SAMPLE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum Error {
    #[error("sample, token, or collection limit exceeded")]
    Limit,
    #[error("expected non-empty tokens")]
    Empty,
    #[error("invalid token encoding at index {0}")]
    Encoding(usize),
    #[error("invalid extraction rule: {0}")]
    Rule(String),
    #[error("token not found")]
    Missing,
    #[error("malformed response")]
    Response,
    #[error("send error: {0}")]
    Send(String),
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Representation {
    #[default]
    Utf8,
    Hex,
    Base64,
    Base64Url,
}

impl Representation {
    fn bytes(self, s: &str, index: usize) -> Result<Vec<u8>, Error> {
        let padded = s.ends_with('=');
        let codec = match self {
            Self::Utf8 => return Ok(s.as_bytes().to_vec()),
            Self::Hex => data::HEXLOWER_PERMISSIVE,
            Self::Base64 if padded => data::BASE64,
            Self::Base64 => data::BASE64_NOPAD,
            Self::Base64Url if padded => data::BASE64URL,
            Self::Base64Url => data::BASE64URL_NOPAD,
        };
        codec
            .decode(s.as_bytes())
            .map_err(|_| Error::Encoding(index))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Position {
    pub counts: BTreeMap<char, usize>,
    pub samples: usize,
    pub entropy_bits: f64,
    /// Pearson statistic against uniform draws from the observed alphabet.
    pub chi_square: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Bit {
    pub ones: usize,
    pub samples: usize,
    pub entropy_bits: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Analysis {
    pub samples: usize,
    pub distinct: usize,
    pub representation: Representation,
    pub positions: Vec<Position>,
    pub bits: Vec<Bit>,
    /// Pearson statistic against uniform bytes, 255 degrees of freedom.
    pub byte_chi_square: f64,
    /// Pearson correlation of adjacent bytes (last wraps to first).
    pub serial_correlation: Option<f64>,
    pub fips: Option<Fips>,
    /// Heuristic upper estimate, not guaranteed cryptographic strength.
    pub effective_bits: f64,
    pub verdict: String,
    pub warnings: Vec<String>,
}

fn entropy(counts: impl Iterator<Item = usize>, total: usize) -> f64 {
    counts
        .filter(|&n| n > 0)
        .map(|n| {
            let p = n as f64 / total as f64;
            -p * p.log2()
        })
        .sum()
}

fn chi(counts: impl ExactSizeIterator<Item = usize>, total: usize) -> f64 {
    let expected = total as f64 / counts.len() as f64;
    counts
        .map(|n| (n as f64 - expected).powi(2) / expected)
        .sum()
}

fn correlation(bytes: &[u8]) -> Option<f64> {
    let mean = bytes.iter().map(|&b| b as f64).sum::<f64>() / bytes.len() as f64;
    let mut variance = 0.;
    let mut covariance = 0.;
    for (&x, &y) in bytes.iter().zip(bytes.iter().cycle().skip(1)) {
        let a = x as f64 - mean;
        variance += a * a;
        covariance += a * (y as f64 - mean);
    }
    (variance > 0.).then(|| covariance / variance)
}

/// Marginal entropy assumes independent positions. Cap it by the decoded
/// bit estimate and, when there are collisions, the empirical collision
/// entropy. Variable positions are weighted by their observed frequency.
pub fn analyze<S: AsRef<str>>(
    tokens: &[S],
    representation: Representation,
) -> Result<Analysis, Error> {
    let n = tokens.len();
    if n == 0 {
        return Err(Error::Empty);
    }
    if n > MAX_TOKENS {
        return Err(Error::Limit);
    }
    let mut positions = Vec::<Position>::new();
    let mut bits = Vec::<Bit>::new();
    let mut histogram = [0; 256];
    let mut stream = Vec::new();
    let mut counts = HashMap::<Vec<u8>, usize>::new();
    let mut total = 0;
    for (i, s) in tokens.iter().enumerate() {
        let token = s.as_ref();
        if token.is_empty() {
            return Err(Error::Empty);
        }
        if token.len() > MAX_TOKEN_BYTES {
            return Err(Error::Limit);
        }
        total += token.len();
        if total > MAX_SAMPLE_BYTES {
            return Err(Error::Limit);
        }
        let bytes = representation.bytes(token, i)?;
        if bytes.is_empty() {
            return Err(Error::Empty);
        }
        for (j, c) in token.chars().enumerate() {
            if positions.len() == j {
                positions.push(Position::default())
            }
            let p = &mut positions[j];
            p.samples += 1;
            *p.counts.entry(c).or_default() += 1;
        }
        for (j, &b) in bytes.iter().enumerate() {
            histogram[b as usize] += 1;
            for k in 0..8 {
                let index = j * 8 + k;
                if index == bits.len() {
                    bits.push(Bit::default())
                }
                let bit = &mut bits[index];
                bit.samples += 1;
                bit.ones += usize::from(b & (128 >> k) != 0);
            }
        }
        stream.extend_from_slice(&bytes);
        *counts.entry(bytes).or_default() += 1;
    }
    let mut character_bits = 0.;
    for pos in &mut positions {
        pos.entropy_bits = entropy(pos.counts.values().copied(), pos.samples);
        pos.chi_square = chi(pos.counts.values().copied(), pos.samples);
        character_bits += pos.entropy_bits * pos.samples as f64 / n as f64;
    }
    let mut bit_sum = 0.;
    for b in &mut bits {
        b.entropy_bits = entropy([b.ones, b.samples - b.ones].into_iter(), b.samples);
        bit_sum += b.entropy_bits * b.samples as f64 / n as f64;
    }
    let mut effective_bits = character_bits.min(bit_sum);
    let mut warnings = Vec::new();
    if n < 100 {
        warnings.push("Fewer than 100 tokens. Position estimates are unstable.".into())
    }
    if stream.len() < 1280 {
        warnings.push("Too few bytes for reliable byte chi-square statistics.".into())
    }
    if positions.iter().any(|p| p.samples != n) {
        warnings
            .push("Lengths vary. Short tokens contribute only to positions they contain.".into())
    }
    if counts.len() < n {
        let collisions = counts
            .values()
            .map(|&c| c as f64 * (c - 1) as f64)
            .sum::<f64>();
        let rate = collisions / (n as f64 * (n - 1) as f64);
        effective_bits = effective_bits.min(-rate.log2()).max(0.);
        warnings.push("Repeated token values reduce the estimated entropy.".into())
    }
    let fips = Fips::test(&stream);
    if fips.is_none() {
        warnings.push("FIPS tests require at least 20,000 bits.".into())
    }
    if representation == Representation::Utf8 && stream.is_ascii() {
        warnings.push(
            "ASCII encodings bias bit tests. Decode hex or Base64 before interpreting them.".into(),
        )
    }
    let serial_correlation = correlation(&stream);
    let verdict = if n < 2 {
        "Insufficient data to measure variation."
    } else if counts.len() == 1 {
        "All sampled tokens are identical."
    } else if counts.len() < n {
        "Repeated tokens observed. Investigate reuse."
    } else if n < 100 {
        "Sample too small for a reliable assessment."
    } else if effective_bits < 64. {
        "Little variation observed. Check fixed fields and generator design."
    } else if fips.as_ref().is_some_and(|f| !f.passed())
        || serial_correlation.is_some_and(|r| r.abs() > 0.2)
    {
        "Statistical patterns detected. Check the encoding and generator."
    } else {
        "No obvious repetition in this sample. Predictability is still possible."
    };
    Ok(Analysis {
        samples: n,
        distinct: counts.len(),
        positions,
        bits,
        representation,
        byte_chi_square: chi(histogram.into_iter(), stream.len()),
        serial_correlation,
        fips,
        effective_bits,
        verdict: verdict.into(),
        warnings,
    })
}
