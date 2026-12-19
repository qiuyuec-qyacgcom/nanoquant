//! Logistic-regression baseline: last 10 bars + context -> 3 action logits.

use crate::nn::linear;
use crate::tcn::{CHANNELS, SEQ_LEN};
use crate::unified::CONTEXT_DIM;
use crate::weights::Weights;

pub struct LogRegExit {
    pub weights: Weights,
}

impl LogRegExit {
    pub fn from_json_str(text: &str) -> Result<Self, String> {
        Ok(Self { weights: Weights::from_json_str(text)? })
    }

    pub fn forward(&self, x: &[f32], c: &[f32]) -> Result<[f32; 3], String> {
        if x.len() != SEQ_LEN * CHANNELS || c.len() != CONTEXT_DIM {
            return Err("logreg: bad input shape".into());
        }
        let mut feat = Vec::with_capacity(10 * CHANNELS + CONTEXT_DIM);
        feat.extend_from_slice(&x[(SEQ_LEN - 10) * CHANNELS..]);
        feat.extend_from_slice(c);
        let out = linear(&self.weights, "lin", &feat, 3)?;
        let mut logits = [0.0f32; 3];
        logits.copy_from_slice(&out);
        Ok(logits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Fixture {
        x: Vec<f32>,
        c: Vec<f32>,
        logits: Vec<f32>,
    }

    #[derive(Deserialize)]
    struct FixtureFile {
        fixtures: Vec<Fixture>,
    }

    #[test]
    fn logreg_python_rust_parity() {
        let model = LogRegExit::from_json_str(include_str!("../parity/logreg_weights.json")).unwrap();
        let fx: FixtureFile =
            serde_json::from_str(include_str!("../parity/logreg_fixture.json")).unwrap();
        for (i, f) in fx.fixtures.iter().enumerate() {
            let out = model.forward(&f.x, &f.c).unwrap();
            for (a, b) in out.iter().zip(&f.logits) {
                assert!((a - b).abs() <= 1e-5, "fixture {i}: got {a} want {b}");
            }
        }
    }
}
