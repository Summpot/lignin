//! Single-threaded paired timings. Both engines see every input in the
//! same sequence. Alternate which engine goes first to limit order bias.
use serde::Serialize;
use std::time::Instant;

#[derive(Default)]
pub struct Timings {
    lignin: Vec<u64>,
    tree_sitter: Vec<u64>,
}

#[derive(Serialize)]
pub struct Measurement {
    pub lignin: Distribution,
    pub tree_sitter: Distribution,
    pub tree_sitter_over_lignin_time: f64,
}

#[derive(Serialize)]
pub struct Distribution {
    pub median_us: f64,
    pub p95_us: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mib_per_second: Option<f64>,
    pub samples_ns: Vec<u64>,
}

fn elapsed(f: impl FnOnce()) -> u64 {
    let start = Instant::now();
    f();
    start.elapsed().as_nanos() as u64
}

impl Timings {
    pub fn pair(&mut self, lignin: impl FnOnce(), tree_sitter: impl FnOnce()) {
        // AB BA BA AB avoids correlating engine order with insert vs delete.
        let (l, t) = if matches!(self.lignin.len() % 4, 0 | 3) {
            (elapsed(lignin), elapsed(tree_sitter))
        } else {
            let time = elapsed(tree_sitter);
            (elapsed(lignin), time)
        };
        self.lignin.push(l);
        self.tree_sitter.push(t);
    }

    pub fn summarize(self, bytes: Option<usize>) -> Measurement {
        let lignin = Distribution::new(self.lignin, bytes);
        let tree_sitter = Distribution::new(self.tree_sitter, bytes);
        Measurement {
            tree_sitter_over_lignin_time: tree_sitter.median_us / lignin.median_us,
            lignin,
            tree_sitter,
        }
    }
}

impl Distribution {
    fn new(samples_ns: Vec<u64>, bytes: Option<usize>) -> Self {
        let mut sorted = samples_ns.clone();
        sorted.sort_unstable();
        let n = sorted.len();
        let median_us = (sorted[(n - 1) / 2] as f64 + sorted[n / 2] as f64) / 2000.0;
        assert!(median_us > 0.0, "increase the input size for this clock");
        Self {
            median_us,
            p95_us: sorted[(n * 95).div_ceil(100) - 1] as f64 / 1000.0,
            mib_per_second: bytes.map(|b| b as f64 * 1e6 / (1024.0 * 1024.0) / median_us),
            samples_ns,
        }
    }
}

#[test]
fn medians_are_in_microseconds_and_ratio_greater_than_one_favors_lignin() {
    let r = Timings {
        lignin: vec![3_000, 1_000, 2_000, 8_000],
        tree_sitter: vec![4_000, 2_000, 6_000, 16_000],
    }
    .summarize(Some(1 << 20));
    assert_eq!(r.lignin.median_us, 2.5);
    assert_eq!(r.lignin.p95_us, 8.0);
    assert_eq!(r.lignin.mib_per_second, Some(400_000.0));
    assert_eq!(r.tree_sitter_over_lignin_time, 2.0);
    assert_eq!(r.lignin.samples_ns[0], 3_000);
}
