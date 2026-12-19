use serde::{Deserialize, Serialize};

/// Historical FIPS 140-2 thresholds on exactly the first 20,000 bits.
/// Run columns are lengths 1 through 5 and 6+, with zero and one rows.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fips {
    pub ones: usize,
    pub monobit_pass: bool,
    pub poker: f64,
    pub poker_pass: bool,
    pub runs: [[usize; 6]; 2],
    pub runs_pass: bool,
    pub longest: usize,
    pub long_run_pass: bool,
}

impl Fips {
    pub fn passed(&self) -> bool {
        self.monobit_pass && self.poker_pass && self.runs_pass && self.long_run_pass
    }

    pub fn test(bytes: &[u8]) -> Option<Self> {
        let bytes = bytes.get(..2500)?;
        let mut ones = 0;
        let mut nibbles = [0usize; 16];
        let mut runs = [[0; 6]; 2];
        let mut last = 0;
        let mut len = 0usize;
        let mut longest = 0;
        for &byte in bytes {
            nibbles[usize::from(byte >> 4)] += 1;
            nibbles[usize::from(byte & 15)] += 1;
            for k in (0..8).rev() {
                let bit = usize::from((byte >> k) & 1);
                ones += bit;
                if last != bit && len != 0 {
                    runs[last][len.min(6) - 1] += 1;
                    len = 0;
                }
                last = bit;
                len += 1;
                longest = longest.max(len);
            }
        }
        runs[last][len.min(6) - 1] += 1;
        let bounds = [
            (2315, 2685),
            (1114, 1386),
            (527, 723),
            (240, 384),
            (103, 209),
            (103, 209),
        ];
        let runs_pass = runs.iter().all(|row| {
            row.iter()
                .zip(bounds)
                .all(|(&n, (lo, hi))| (lo..=hi).contains(&n))
        });
        let poker = 16.0 / 5000.0 * nibbles.iter().map(|&n| (n * n) as f64).sum::<f64>() - 5000.;
        Some(Self {
            ones,
            monobit_pass: ones > 9725 && ones < 10275,
            poker,
            poker_pass: poker > 2.16 && poker < 46.17,
            runs,
            runs_pass,
            longest,
            long_run_pass: longest < 26,
        })
    }
}
