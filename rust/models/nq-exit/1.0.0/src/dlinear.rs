//! DLinear baseline: moving-average decomposition + linear projections + context.

use crate::nn::{linear, relu_in_place};
use crate::tcn::{CHANNELS, SEQ_LEN};
use crate::unified::CONTEXT_DIM;
use crate::weights::Weights;

pub struct DLinearExit {
    pub weights: Weights,
}

impl DLinearExit {
    pub fn from_json_str(text: &str) -> Result<Self, String> {
        Ok(Self { weights: Weights::from_json_str(text)? })
    }

    pub fn forward(&self, x: &[f32], c: &[f32]) -> Result<[f32; 3], String> {
        let w = &self.weights;
        if x.len() != SEQ_LEN * CHANNELS || c.len() != CONTEXT_DIM {
            return Err("dlinear: bad input shape".into());
        }
        // Moving average with replicate padding 12 on both sides, kernel 25, stride 1.
        let mut tr = vec![0.0f32; SEQ_LEN * CHANNELS];
        let mut season = vec![0.0f32; SEQ_LEN * CHANNELS];
        for ch in 0..CHANNELS {
            for t in 0..SEQ_LEN {
                let mut sum = 0.0f32;
                for k in 0..25 {
                    let p = t + k;
                    let idx = p.saturating_sub(12).min(SEQ_LEN - 1);
                    sum += x[idx * CHANNELS + ch];
                }
                let avg = sum / 25.0;
                tr[t * CHANNELS + ch] = avg;
                season[t * CHANNELS + ch] = x[t * CHANNELS + ch] - avg;
            }
        }
        let mut ht = linear(w, "trend", &tr, 64)?;
        relu_in_place(&mut ht);
        let mut hs = linear(w, "season", &season, 64)?;
        relu_in_place(&mut hs);
        let mut hc = linear(w, "ctx", c, 32)?;
        relu_in_place(&mut hc);
        let mut h = Vec::with_capacity(160);
        h.extend_from_slice(&ht);
        h.extend_from_slice(&hs);
        h.extend_from_slice(&hc);
        relu_in_place(&mut h);
        let mut h2 = linear(w, "head.1", &h, 64)?;
        relu_in_place(&mut h2);
        let out = linear(w, "head.3", &h2, 3)?;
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
    fn dlinear_python_rust_parity() {
        let Ok(weights) = std::fs::read_to_string(format!(
            "{}/parity/dlinear_weights.json",
            env!("CARGO_MANIFEST_DIR")
        )) else {
            return;
        };
        let model = DLinearExit::from_json_str(&weights).unwrap();
        let fx: FixtureFile =
            serde_json::from_str(include_str!("../parity/dlinear_fixture.json")).unwrap();
        for (i, f) in fx.fixtures.iter().enumerate() {
            let out = model.forward(&f.x, &f.c).unwrap();
            for (a, b) in out.iter().zip(&f.logits) {
                assert!((a - b).abs() <= 1e-5, "fixture {i}: got {a} want {b}");
            }
        }
    }
}
